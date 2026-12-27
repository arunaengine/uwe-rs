//! Replays a recorded task with pinned inputs and compares its result.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use content_store::Store;
use run_database::{Database, Log, RunStart, TaskDetail};
use task_model::{Digest, TreeEntry};
use workflow_graph::{Driver, DriverError, Engine, Language, Outcome, Task, TaskId, Writable};

use super::duration;
use crate::arguments::Arguments;
use crate::setup::Setup;
use crate::{Failure, failure, runs};

/// How many of the last lines of each standard output and error the text shows; the page shows
/// them whole.
const LOG_LINES: usize = 20;

pub fn command(arguments: &Arguments) -> Result<(), Failure> {
    let run = arguments.target.as_ref().map(|run| run.to_string_lossy());
    let task = (arguments.targets.first()).and_then(|task| task.parse::<u64>().ok());
    let (Some(run), Some(task)) = (run, task) else {
        return Err(Failure::usage(
            "uwe: name a run and the number of one of its tasks, like `uwe replay \
             1a0f1cc4c10-3a2487 4`; `uwe runs` lists the runs",
        ));
    };
    let broken = |error: run_database::DatabaseError| failure(error.to_string());
    let database = runs::open(arguments)?;
    let original = super::run(&database, &run)?;
    if original.simulated {
        return Err(failure(format!(
            "uwe: run {run} was simulated, so its files are made up and its tasks cannot \
             be replayed; replay a task of a run with a real executor"
        )));
    }
    let Some(detail) = database.task(&run, task).map_err(broken)? else {
        return Err(failure(format!("uwe: run {run} has no task {task}")));
    };
    if detail.description.is_no_op() {
        return Err(failure(format!(
            "uwe: task {task} of run {run} does nothing: it has neither a command nor an image"
        )));
    }
    // A replay runs for real, by default on this machine, with the store of the run.
    let mut arguments = arguments.clone();
    let executor = arguments
        .executor
        .get_or_insert_with(|| "local".into())
        .clone();
    if executor == "simulator" {
        return Err(Failure::usage(
            "uwe: a replay runs the task for real; use -executor local or another executor \
             that runs tasks",
        ));
    }
    if arguments.store.is_none() {
        arguments.store = original.store.clone();
    }
    let setup = Setup::load(&arguments)?;
    let _registry = setup.registry.enter().map_err(Failure::setup)?;
    let store = match crate::repeat::kept_by(&setup, &original)? {
        Some(store) => store,
        None => setup.store(&arguments)?,
    };
    let id = crate::run_id();
    let folder = crate::repeat::restoration_folder(&crate::cache_directory().join("replays"), &id)?;
    let (replayed, from_store) = replayed_task(&detail, &store, &folder)?;
    let language: Language = serde_json::from_value(original.language.clone().into())
        .map_err(|_| failure(format!("uwe: run {run} has an unknown language")))?;
    let mut executor_of_run = crate::executor(
        &arguments,
        &setup,
        &id,
        true,
        false,
        &crate::repeat::Pinned::default(),
        // A replay asks for what the task asked for in its run.
        &crate::resources::Measures::default(),
    )?;
    let start = RunStart {
        id: id.clone(),
        resumes: None,
        workflow: original.workflow.clone(),
        language,
        revision: original.revision.clone(),
        arguments: std::env::args().skip(1).collect(),
        parameters: original.parameters.clone(),
        executor: executor.clone(),
        simulated: false,
        store: Some(setup.store_location(&arguments)),
        program: Some(env!("UWE_IDENTITY").to_owned()),
        launch: (std::env::current_dir().ok()).map(|folder| folder.to_string_lossy().into_owned()),
        workflow_folder: original.workflow_folder.clone(),
        repeats: None,
    };
    let mut recorder = runs::open(&arguments)?
        .record(&start)
        .map_err(|error| failure(format!("uwe: {error}")))?;
    recorder.replays(&run, task);
    let telemetry = setup
        .telemetry
        .as_ref()
        .and_then(|telemetry| telemetry.start(&arguments, &mut recorder));
    eprintln!(
        "uwe: replaying task {task} {} of run {run} as run {id} on {executor}",
        replayed.name
    );
    let mut driver = Replay {
        language,
        task: Some(replayed),
        outcome: None,
    };
    let interrupt = crate::stop_on_interrupt();
    let execution = Engine::new(executor_of_run.as_mut())
        .retries(arguments.machine_retries.unwrap_or(2))
        .retry_delay(std::time::Duration::from_millis(
            arguments.retry_delay_ms.unwrap_or(1_000),
        ))
        .observer(&mut recorder)
        .cancel(interrupt.clone())
        .run(&original.workflow, &mut driver);
    interrupt.cancel();
    crate::close(recorder);
    if let Some(telemetry) = telemetry {
        telemetry.finish();
    }
    if driver.outcome.is_some() {
        let files = executor_of_run.files();
        print!(
            "{}",
            report(&database, &run, &id, task, &from_store, files.as_deref())?
        );
    }
    execution.into_result().map(|_| ()).map_err(Failure::from)
}

/// Restores recorded input bytes before running a task alone in its recorded image.
fn replayed_task(
    detail: &TaskDetail,
    store: &Store,
    folder: &Path,
) -> Result<(Task, Vec<String>), Failure> {
    keep_newer(detail, store)?;
    let mut task = detail.description.clone();
    let mut from_store = Vec::new();
    task.after.clear();
    if let Some(image) = detail
        .attempts
        .last()
        .and_then(|attempt| attempt.image.clone())
    {
        task.image = Some(image);
    }
    let runtime = crate::changes::runtime()?;
    for (index, input) in task.inputs.iter_mut().enumerate() {
        if input.content.is_some() {
            continue;
        }
        let recorded = (detail.inputs.iter()).find(|file| file.path == input.path);
        // The run may have found a folder where the task does not say so.
        input.directory |= recorded.is_some_and(|file| file.directory);
        let recorded = recorded.and_then(|file| file.digest.clone());
        let gone = || {
            failure(format!(
                "uwe: the recorded input `{}` cannot be restored or verified: {}",
                input.path, input.source
            ))
        };
        let digest: Digest = recorded
            .and_then(|digest| digest.parse().ok())
            .ok_or_else(gone)?;
        if matches!(input.writable, Writable::InPlace | Writable::Shared) {
            let place = Path::new(&input.source)
                .canonicalize()
                .map_err(|_| gone())?;
            if Digest::sha256(place.to_string_lossy().as_bytes()) != digest {
                return Err(gone());
            }
            continue;
        }
        let target = folder.join(index.to_string());
        std::fs::create_dir_all(&target).map_err(|_| gone())?;
        if input.directory {
            let copy = runtime
                .block_on(runs::kept_tree(store, &digest.to_string(), &target))
                .ok_or_else(gone)?;
            input.source = copy.to_string_lossy().into_owned();
        } else {
            let copy = target.join("input");
            let retained = runtime.block_on(store.materialize_content(&digest, &copy));
            if retained.is_err() {
                if input.source.contains("://") {
                    return Err(gone());
                }
                std::fs::copy(&input.source, &copy).map_err(|_| gone())?;
                let (actual, _) = runtime
                    .block_on(content_store::hash_file(&copy))
                    .map_err(|_| gone())?;
                if actual != digest {
                    let _ = std::fs::remove_file(&copy);
                    return Err(gone());
                }
            }
            use std::os::unix::fs::PermissionsExt;
            if input.executable
                || std::fs::metadata(&input.source)
                    .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
            {
                std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755))
                    .map_err(|_| gone())?;
            }
            input.source = copy.to_string_lossy().into_owned();
        }
        from_store.push(input.path.clone());
    }
    Ok((task, from_store))
}

/// Refuses to replay a task of a shared folder, like a Snakemake job, that would write over
/// other content there than the task made, like the result of a later run.
fn keep_newer(detail: &TaskDetail, store: &Store) -> Result<(), Failure> {
    let task = &detail.description;
    if !(task.inputs.iter()).any(|input| input.writable == Writable::Shared) {
        return Ok(());
    }
    let runtime = crate::changes::runtime()?;
    // The job names its outputs in the folder by their whole paths; a failed one has no digests.
    for declared in &task.outputs {
        let place = Path::new(declared);
        let made = (detail.outputs.iter()).find(|output| Path::new(&output.path) == place);
        let digest = made.and_then(|made| made.digest.clone());
        // What uwe makes itself after a job, like an empty log, has none. Only without content
        // is it surely not of a later run.
        let written = |file: &Path| {
            std::fs::metadata(file).is_ok_and(|found| found.is_file() && found.len() > 0)
        };
        let holds = || written(place) || files_below(place).iter().any(|file| written(file));
        if digest.is_none() && detail.row.state == "succeeded" && !holds() {
            continue;
        }
        let digest = digest.unwrap_or_default();
        let tree = made
            .filter(|made| made.directory)
            .and_then(|_| runtime.block_on(store.get_tree(&digest.parse().ok()?)).ok());
        let files: Vec<(PathBuf, String)> = match tree {
            Some(tree) => {
                let listed = (tree.entries.into_iter()).filter_map(|entry| match entry {
                    TreeEntry::File { path, digest, .. } => {
                        Some((place.join(path), digest.to_string()))
                    }
                    _ => None,
                });
                let mut files: Vec<_> = listed.collect();
                // The job makes its folder anew, without what came later than uwe's own stamp.
                let mut later = files_below(place);
                later.retain(|file| {
                    !file.ends_with(".snakemake_timestamp")
                        && !files.iter().any(|(listed, _)| listed == file)
                });
                files.extend(later.into_iter().map(|file| (file, String::new())));
                files
            }
            None => vec![(place.to_owned(), digest)],
        };
        for (file, digest) in files {
            let now = runtime.block_on(content_store::hash_file(&file));
            if file.exists() && !now.is_ok_and(|(now, _)| now.to_string() == digest) {
                return Err(failure(format!(
                    "uwe: {} may not be as the task left it, and a replay would write over it; \
                     move it away to replay the task",
                    file.display()
                )));
            }
        }
    }
    Ok(())
}

/// The files and links in a folder and its folders.
fn files_below(folder: &Path) -> Vec<PathBuf> {
    let (mut files, mut folders) = (Vec::new(), vec![folder.to_owned()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            match entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                true => folders.push(entry.path()),
                false => files.push(entry.path()),
            }
        }
    }
    files
}

/// How the replay compares with the task as it ran, and the end of the logs of both. The inputs
/// that came from the store by their digest have the same content by their digest, wherever
/// they are now.
fn report(
    database: &Database,
    run: &str,
    replay: &str,
    task: u64,
    from_store: &[String],
    files: Option<&dyn workflow_graph::Files>,
) -> Result<String, Failure> {
    let broken = |error: run_database::DatabaseError| failure(error.to_string());
    let (Some(before), Some(now)) = (
        database.task(run, task).map_err(broken)?,
        database.task(replay, task).map_err(broken)?,
    ) else {
        return Ok(String::new());
    };
    let comparison = database.compare(run, replay).map_err(broken)?;
    let pair = (comparison.iter())
        .flat_map(|comparison| &comparison.tasks)
        .find(|pair| pair.second.as_ref().is_some_and(|side| side.task == task));
    let mut text = format!(
        "task {task} {} of run {run}, replayed as run {replay}:\n",
        now.row.name
    );
    let code = |detail: &TaskDetail| {
        detail
            .row
            .exit_code
            .map_or_else(|| "none".to_owned(), |code| code.to_string())
    };
    let _ = writeln!(
        text,
        "  exit code: {} before, {} now",
        code(&before),
        code(&now)
    );
    let time = |detail: &TaskDetail| match (detail.row.started, detail.row.ended) {
        (Some(started), Some(ended)) => duration(ended - started),
        _ => "unknown".to_owned(),
    };
    let _ = writeln!(text, "  time: {} before, {} now", time(&before), time(&now));
    match before.row.reused.as_deref() {
        Some("cache") => text.push_str("  before, its result came from the cache\n"),
        Some(earlier) => {
            let _ = writeln!(text, "  before, its result came from run {earlier}");
        }
        None => {}
    }
    if let Some(image) = now
        .attempts
        .last()
        .and_then(|attempt| attempt.image.as_deref())
    {
        let _ = writeln!(text, "  image: {image}");
    }
    for path in from_store {
        let _ = writeln!(
            text,
            "  - the input `{path}` was restored and verified against its recorded digest"
        );
    }
    if let Some(pair) = pair {
        let moved = |line: &&String| {
            (from_store.iter())
                .any(|path| line.starts_with(&format!("the input `{path}` comes from ")))
        };
        for line in pair
            .changes
            .iter()
            .filter(|line| !moved(line))
            .chain(&pair.outputs)
        {
            let _ = writeln!(text, "  - {line}");
        }
        let compared = !before.outputs.is_empty() && !now.outputs.is_empty();
        if compared && pair.outputs.is_empty() {
            text.push_str("  every output has the same content as before\n");
        }
    }
    for (title, stream) in [("standard output", "stdout"), ("standard error", "stderr")] {
        let log = |run: &str, detail: &TaskDetail| -> Result<Option<Log>, Failure> {
            match detail.attempts.last() {
                Some(attempt) => database
                    .log(run, task, attempt.number, stream)
                    .map_err(broken),
                None => Ok(None),
            }
        };
        for (when, found) in [("before", log(run, &before)?), ("now", log(replay, &now)?)] {
            let _ = writeln!(text, "{title} {when}:");
            match found {
                None => text.push_str("  (empty)\n"),
                Some(mut log) => {
                    run_page::log_tail(
                        &mut log,
                        files.unwrap_or(&workflow_graph::LocalFiles),
                        run_database::LOG_LIMIT,
                    )
                    .map_err(|error| failure(format!("uwe: cannot read retained log: {error}")))?;
                    let lines: Vec<&str> = log.text.lines().collect();
                    let skipped = lines.len().saturating_sub(LOG_LINES);
                    if skipped > 0 || !log.whole {
                        text.push_str("  ... (the page shows the whole text)\n");
                    }
                    for line in &lines[skipped..] {
                        let _ = writeln!(text, "  {line}");
                    }
                }
            }
        }
    }
    Ok(text)
}

/// The driver of a replay: it asks for the one task, and fails the run when the task fails.
struct Replay {
    language: Language,
    task: Option<Task>,
    outcome: Option<Outcome>,
}

impl Replay {
    /// Whether the task ended with a code that its workflow accepts.
    fn accepted(&self) -> bool {
        (self.task.iter().zip(&self.outcome)).any(|(task, outcome)| match outcome.exit_code {
            0 => !task.zero_fails,
            code => task.success_codes.contains(&code),
        })
    }
}

impl Driver for Replay {
    fn language(&self) -> Language {
        self.language
    }

    fn start(&mut self) -> Result<Vec<Task>, DriverError> {
        Ok(self.task.iter().cloned().collect())
    }

    fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
        self.outcome = Some(outcome);
        Ok(Vec::new())
    }

    fn take_acceptance(&mut self, _task: TaskId, _attempt: u32) -> bool {
        self.accepted()
    }

    fn finish(&mut self) -> Result<(), DriverError> {
        match &self.outcome {
            Some(outcome) if !self.accepted() => Err(DriverError::new(format!(
                "the replayed task failed with exit code {}",
                outcome.exit_code
            ))),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workflow_graph::Input;

    #[test]
    fn accepts_success_codes() {
        for (exit_code, accepted) in [(0, true), (1, true), (2, false)] {
            let mut driver = Replay {
                language: Language::Cwl,
                task: Some(Task {
                    success_codes: [1].into(),
                    ..Task::default()
                }),
                outcome: None,
            };
            driver.start().unwrap();
            let outcome = Outcome {
                exit_code,
                ..Outcome::default()
            };
            driver.complete(outcome).unwrap();
            // The record of the run shows the task as a success only with this.
            let taken = driver.take_acceptance(TaskId(0), 1);
            assert_eq!(taken, accepted, "exit {exit_code}");
            assert_eq!(driver.finish().is_ok(), accepted, "exit {exit_code}");
        }
    }

    /// A task that takes only other exit codes than 0 fails also in its replay with 0.
    #[test]
    fn refuses_unlisted_zero() {
        let wdl = |codes: &str, inputs: &str| {
            format!(
                "version 1.1\ntask t {{\n  input {{ {inputs} }}\n  command <<< true >>>\n  runtime {{ \
                 container: \"debian:12\" returnCodes: {codes} }}\n}}\n"
            )
        };
        let cwl = "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: 'true'\nsuccessCodes: [1]\npermanentFailCodes: [0]\ninputs: []\noutputs: []\n";
        let mut wrong = Vec::new();
        for (name, text, zero) in [
            ("one.wdl", wdl("1", ""), false),
            ("both.wdl", wdl("[0, 1]", ""), true),
            // A code from an input keeps the task with the driver of WDL.
            ("given.wdl", wdl("code", "Int code = 1"), false),
            ("fails.cwl", cwl.to_owned(), false),
        ] {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join(name), text).unwrap();
            let mut settings = crate::run::Settings::new(root.path().join(name));
            settings.executor = Some("simulator".into());
            settings.database = Some(root.path().join("runs.sqlite"));
            settings.cache_folder = Some(root.path().join("cache"));
            settings.setup = Some(Setup::default());
            let ran = crate::RunRequest::new(settings).run_blocking();
            let ran = ran.unwrap_or_else(|error| panic!("{name}: {}", error.message));
            assert!(ran.execution.error.is_none(), "{name}");
            let database = Database::open(&root.path().join("runs.sqlite")).unwrap();
            let task = database.tasks(&ran.id).unwrap()[0].id;
            let recorded = database.task(&ran.id, task).unwrap().unwrap();
            for (exit_code, accepted) in [(0, zero), (1, true), (2, false)] {
                let mut driver = Replay {
                    language: Language::Wir,
                    task: Some(recorded.description.clone()),
                    outcome: Some(Outcome {
                        exit_code,
                        ..Outcome::default()
                    }),
                };
                if driver.finish().is_ok() != accepted {
                    wrong.push(format!("{name} with exit code {exit_code}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn displays_deferred_logs() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("runs.sqlite");
        let log = root.path().join("stdout");
        let bytes = b"retained stdout\n";
        std::fs::write(&log, bytes).unwrap();
        for id in ["original", "replayed"] {
            let start = RunStart {
                id: id.into(),
                resumes: None,
                workflow: "/work/main.nf".into(),
                language: Language::Nextflow,
                revision: None,
                arguments: vec![],
                parameters: vec![],
                executor: "local".into(),
                simulated: false,
                store: None,
                program: None,
                launch: None,
                workflow_folder: None,
                repeats: None,
            };
            let mut recorder = Database::open(&path).unwrap().record(&start).unwrap();
            let task = Task {
                id: TaskId(1),
                defer_logs: true,
                ..Task::default()
            };
            recorder.requested(&task, &[]);
            recorder.started(task.id, 1);
            recorder.finished(
                &Outcome {
                    id: task.id,
                    stdout_log: Some(workflow_graph::Stream {
                        location: log.to_string_lossy().into_owned(),
                        digest: Digest::sha256(bytes).to_string(),
                        size: bytes.len() as u64,
                    }),
                    ..Outcome::default()
                },
                1,
                false,
            );
            recorder.ended(None);
            recorder.close().unwrap();
        }
        let database = Database::open(&path).unwrap();
        let text = report(&database, "original", "replayed", 1, &[], None).unwrap();
        assert!(text.contains("standard output before:\n  retained stdout\n"));
        assert!(text.contains("standard output now:\n  retained stdout\n"));
    }

    #[test]
    fn restores_recorded_inputs() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("reference.fa");
        std::fs::write(&local, "original").unwrap();
        let store = Store::local(&root.path().join("store")).unwrap();
        let runtime = crate::changes::runtime().unwrap();
        let (digest, size) = runtime.block_on(store.put_file(&local)).unwrap();
        let tree = task_model::Tree {
            entries: vec![TreeEntry::File {
                path: "reference.fa".into(),
                digest: digest.clone(),
                size,
                executable: false,
            }],
        };
        let folder = runtime.block_on(store.put_tree(&tree)).unwrap();
        let path = root.path().join("runs.sqlite");
        let start = RunStart {
            id: "recorded".into(),
            resumes: None,
            workflow: "/work/main.nf".into(),
            language: Language::Nextflow,
            revision: None,
            arguments: vec![],
            parameters: vec![],
            executor: "local".into(),
            simulated: false,
            store: None,
            program: None,
            launch: None,
            workflow_folder: None,
            repeats: None,
        };
        let mut recorder = Database::open(&path).unwrap().record(&start).unwrap();
        let place = local.canonicalize().unwrap();
        let path_digest = Digest::sha256(place.to_string_lossy().as_bytes());
        for (id, source, writable, digest) in [
            (
                1,
                local.to_string_lossy().into_owned(),
                Writable::No,
                &digest,
            ),
            (
                2,
                "https://example.org/reference.fa".into(),
                Writable::No,
                &digest,
            ),
            (
                3,
                local.to_string_lossy().into_owned(),
                Writable::InPlace,
                &path_digest,
            ),
            // A `path` of Nextflow that the run found to be a folder.
            (4, "s3://bucket/reference".into(), Writable::No, &folder),
        ] {
            let task = Task {
                id: TaskId(id),
                inputs: vec![Input {
                    path: "reference.fa".into(),
                    source,
                    writable,
                    ..Input::default()
                }],
                ..Task::default()
            };
            recorder.requested(&task, &[]);
            recorder.started(task.id, 1);
            recorder.finished(
                &Outcome {
                    id: task.id,
                    inputs: [("reference.fa".into(), digest.to_string())].into(),
                    input_folders: (id == 4)
                        .then(|| "reference.fa".into())
                        .into_iter()
                        .collect(),
                    ..Outcome::default()
                },
                1,
                false,
            );
        }
        recorder.ended(None);
        recorder.close().unwrap();
        std::fs::write(&local, "changed").unwrap();
        let database = Database::open(&path).unwrap();
        for id in [1, 2] {
            let detail = database.task("recorded", id).unwrap().unwrap();
            let (task, _) =
                replayed_task(&detail, &store, &root.path().join(format!("replay-{id}"))).unwrap();
            assert_eq!(std::fs::read(&task.inputs[0].source).unwrap(), b"original");
            let empty = Store::local(&root.path().join("empty")).unwrap();
            assert!(
                replayed_task(&detail, &empty, &root.path().join(format!("missing-{id}"))).is_err()
            );
        }
        let detail = database.task("recorded", 4).unwrap().unwrap();
        let (task, _) = replayed_task(&detail, &store, &root.path().join("folder")).unwrap();
        let restored = Path::new(&task.inputs[0].source).join("reference.fa");
        assert_eq!(std::fs::read(restored).unwrap(), b"original");
        assert!(task.inputs[0].directory);
        let detail = database.task("recorded", 3).unwrap().unwrap();
        let empty = Store::local(&root.path().join("empty")).unwrap();
        let folder = root.path().join("in-place");
        let (task, from_store) = replayed_task(&detail, &empty, &folder).unwrap();
        assert_eq!(task.inputs[0].source, local.to_string_lossy());
        assert_eq!(task.inputs[0].writable, Writable::InPlace);
        assert_eq!(std::fs::read(&task.inputs[0].source).unwrap(), b"changed");
        assert!(from_store.is_empty());
        assert!(!folder.exists());
        std::fs::remove_file(&local).unwrap();
        assert!(replayed_task(&detail, &empty, &folder).is_err());
        std::fs::write(&local, "original").unwrap();
        let detail = database.task("recorded", 1).unwrap().unwrap();
        let empty = Store::local(&root.path().join("empty")).unwrap();
        let (task, _) = replayed_task(&detail, &empty, &root.path().join("verified")).unwrap();
        std::fs::write(&local, "changed again").unwrap();
        assert_eq!(std::fs::read(&task.inputs[0].source).unwrap(), b"original");
    }

    /// A Snakemake job runs again in its working folder, where another run may have written
    /// newer results since.
    #[test]
    fn keeps_newer_results() {
        let root = tempfile::tempdir().unwrap();
        let workdir = root.path().canonicalize().unwrap().join("work");
        std::fs::create_dir_all(workdir.join("tables")).unwrap();
        let store = Store::local(&root.path().join("store")).unwrap();
        let runtime = crate::changes::runtime().unwrap();
        let (result, table) = (workdir.join("result.txt"), workdir.join("tables/a.txt"));
        // The session makes an empty log after the job, so the record has no digest of it.
        let log = workdir.join("job.log");
        std::fs::write(&log, "").unwrap();
        std::fs::write(&result, "first").unwrap();
        std::fs::write(&table, "first").unwrap();
        std::fs::write(workdir.join("tables/.snakemake_timestamp"), "").unwrap();
        let (file, size) = runtime.block_on(store.put_file(&result)).unwrap();
        let tree = task_model::Tree {
            entries: vec![TreeEntry::File {
                path: "a.txt".into(),
                digest: file.clone(),
                size,
                executable: false,
            }],
        };
        let folder = runtime.block_on(store.put_tree(&tree)).unwrap();
        let shown = |path: &Path| path.to_string_lossy().into_owned();
        // The runner reports the outputs of the job by their whole paths.
        let output = |path: &Path, directory: bool, digest: &Digest| workflow_graph::OutputFile {
            path: shown(path),
            location: "runs/original/1/1/outputs".into(),
            directory,
            size: Some(size),
            digest: Some(digest.to_string()),
        };
        let place = Digest::sha256(shown(&workdir).as_bytes());
        let task = Task {
            id: TaskId(1),
            inputs: vec![Input {
                path: shown(&workdir),
                source: shown(&workdir),
                directory: true,
                writable: Writable::Shared,
                ..Input::default()
            }],
            outputs: vec![
                shown(&result),
                format!("{}/", shown(&workdir.join("tables"))),
                shown(&log),
            ],
            workdir: Some(shown(&workdir)),
            ..Task::default()
        };
        let start = RunStart {
            id: "original".into(),
            resumes: None,
            workflow: shown(&workdir.join("Snakefile")),
            language: Language::Snakemake,
            revision: None,
            arguments: vec![],
            parameters: vec![],
            executor: "local".into(),
            simulated: false,
            store: None,
            program: None,
            launch: None,
            workflow_folder: None,
            repeats: None,
        };
        let path = root.path().join("runs.sqlite");
        let mut recorder = Database::open(&path).unwrap().record(&start).unwrap();
        recorder.requested(&task, &[]);
        recorder.started(task.id, 1);
        let outcome = Outcome {
            id: task.id,
            inputs: [(shown(&workdir), place.to_string())].into(),
            files: vec![
                output(&result, false, &file),
                output(&workdir.join("tables"), true, &folder),
            ],
            ..Outcome::default()
        };
        recorder.finished(&outcome, 1, false);
        recorder.ended(None);
        recorder.close().unwrap();
        let database = Database::open(&path).unwrap();
        let mut detail = database.task("original", 1).unwrap().unwrap();
        let replayed = |detail: &TaskDetail| {
            let made = replayed_task(detail, &store, &root.path().join("replay"));
            made.map(|_| ()).map_err(|error| error.message)
        };
        assert_eq!(replayed(&detail), Ok(()), "the files are those of the run");
        for newer in [&result, &table] {
            std::fs::write(newer, "newer").unwrap();
            let refused = replayed(&detail).expect_err("a newer result lies there");
            assert!(refused.contains(&shown(newer)), "{refused}");
            std::fs::remove_file(newer).unwrap();
            assert_eq!(replayed(&detail), Ok(()), "nothing lies there");
        }
        let added = workdir.join("tables/deep/b.txt");
        std::fs::create_dir_all(added.parent().unwrap()).unwrap();
        std::fs::write(&added, "added").unwrap();
        let refused = replayed(&detail).expect_err("a later run added a file");
        assert!(refused.contains(&shown(&added)), "{refused}");
        std::fs::remove_file(&added).unwrap();
        std::fs::write(&log, "why a later run failed").unwrap();
        let refused = replayed(&detail).expect_err("a later run filled the log");
        assert!(refused.contains(&shown(&log)), "{refused}");
        std::fs::write(&log, "").unwrap();
        // A job that failed made nothing, so what lies there now is of another run.
        detail.outputs.clear();
        detail.row.state = "failed".into();
        std::fs::write(&result, "newer").unwrap();
        assert!(replayed(&detail).is_err());
    }
}
