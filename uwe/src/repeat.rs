//! Restores recorded workflow sources and inputs to repeat a pinned run.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use content_store::{Store, layout};
use run_database::{Database, Run, Source, SourceKind};
use storage::Fetched;
use task_model::Digest;

use crate::arguments::Arguments;
use crate::changes::{self, broken, runtime};
use crate::setup::Setup;
use crate::{Failure, Ran, cache_directory, execute, failure, finish, runs};

/// What a repeat of a run pins in the new run; nothing for other runs.
#[derive(Clone, Debug, Default)]
pub struct Pinned {
    /// The run that the new run repeats.
    pub repeats: Option<String>,
    /// Images by the names that tasks give them, pinned to the digests that the run ran at.
    pub images: HashMap<String, String>,
    /// Remote files that the new run reads from copies of what the run read.
    pub files: Vec<Fetched>,
}

/// `uwe repeat <run>`: what changed since the run, the run again with what it pinned, and
/// the steps whose outputs differ from those of the run.
pub fn command(arguments: &Arguments) -> Result<(), Failure> {
    let database = runs::open(arguments)?;
    let run = changes::named_run(&database, arguments, "repeat")?;
    if run.state == "running" {
        return Err(failure(format!(
            "uwe: run {} is still running; repeat it when it has ended",
            run.id
        )));
    }
    changes::repeatable(&run)?;
    // Relative paths that the workflow names start where the run started, as they did then.
    if let Some(launch) = run.launch.as_deref()
        && !Path::new(launch).is_dir()
    {
        return Err(failure(format!(
            "uwe: run {} started in {launch}, which is gone, and its relative paths start there; \
             make the folder again to repeat the run",
            run.id
        )));
    }
    let setup = Setup::load(arguments)?;
    let registry = setup.registry.enter().map_err(Failure::setup)?;
    let changes = changes::found(&database, run.clone(), &setup.storage, &changes::registry)?;
    eprint!("{}", changes::report(&changes));
    let store = kept_by(&setup, &run)?;
    let folder = restoration_folder(&cache_directory().join("repeats"), &run.id)?;
    let mut repeated = changes::recorded_arguments(&database, &run)?;
    chosen_here(&mut repeated, arguments);
    if changes.sources_changed() {
        restore(&database, &run, store.as_ref(), &folder, &mut repeated)?;
    }
    let pinned = Pinned {
        repeats: Some(run.id.clone()),
        images: images(&database, &run)?,
        files: remote_files(&database, &run, store.as_ref(), &folder)?,
    };
    if let Some(launch) = &run.launch {
        std::env::set_current_dir(launch)
            .map_err(|error| Failure::setup(format!("uwe: cannot work in {launch}: {error}")))?;
    }
    drop(registry);
    let Ran { execution, id, .. } = execute(&repeated, false, &pinned)?;
    let differences = (runs::open(arguments)?.compare_steps(&run.id, &id)).map_err(broken)?;
    eprint!("{}", compared(&run, &id, &differences));
    finish(execution)
}

/// The options of `uwe repeat` that choose where and how the run runs again: its executor
/// and store, the settings of the executor, the page, and the reproducibility check. The
/// workflow and its parameters stay those of the run.
pub(crate) fn chosen_here(repeated: &mut Arguments, given: &Arguments) {
    macro_rules! take {
        ($($field:ident),*) => {
            $(if given.$field.is_some() { repeated.$field = given.$field.clone(); })*
        };
    }
    take!(
        executor,
        store,
        config_file,
        tes_server,
        slurm_container,
        slurm_options,
        kubeconfig,
        kubernetes_namespace,
        default_image,
        max_pending,
        machine_retries,
        retry_delay_ms,
        task_seconds,
        order,
        database,
        address,
        port,
        check_reproducibility
    );
    repeated.page |= given.page;
    repeated.resume = None;
}

pub(crate) fn restoration_folder(root: &Path, run: &str) -> Result<PathBuf, Failure> {
    let parent = root.join(run);
    std::fs::create_dir_all(&parent).map_err(|error| Failure::setup(error.to_string()))?;
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for number in 0_u64.. {
        let folder = parent.join(format!("{}-{now}-{number}", std::process::id()));
        match std::fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(Failure::setup(error.to_string())),
        }
    }
    unreachable!()
}

/// The store that kept the files of the run: none for a simulated run.
pub fn kept_by(setup: &Setup, run: &Run) -> Result<Option<Store>, Failure> {
    let Some(location) = &run.store else {
        return Ok(None);
    };
    let at = Arguments {
        store: Some(location.clone()),
        ..Arguments::default()
    };
    setup.store(&at).map(Some)
}

/// Puts the files of the workflow and of the command line of the run, as the run had them,
/// into `folder`, and points the command line at them.
fn restore(
    database: &Database,
    run: &Run,
    store: Option<&Store>,
    folder: &Path,
    repeated: &mut Arguments,
) -> Result<(), Failure> {
    let Some(store) = store else {
        return Err(failure(format!(
            "uwe: the files of the workflow changed since run {}, and a simulated run keeps \
             no copy of them; restore them, or run the workflow again with `uwe run`",
            run.id
        )));
    };
    let sources = database.sources(&run.id).map_err(broken)?;
    let (Some(workflow_folder), false) = (&run.workflow_folder, sources.is_empty()) else {
        return Err(failure(format!(
            "uwe: run {} recorded no files of its workflow, so its workflow cannot be \
             restored",
            run.id
        )));
    };
    let workflow = folder.join("workflow");
    let runtime = runtime()?;
    let mut named: HashMap<PathBuf, PathBuf> = HashMap::new();
    for (index, source) in sources.iter().enumerate() {
        let target = match source.kind {
            SourceKind::Workflow => workflow.join(&source.path),
            SourceKind::Named => {
                let place = Path::new(&source.path);
                // An unchanged file stays at its place, as it may name files beside it.
                let now = runtime.block_on(content_store::hash_file(place));
                if now.is_ok_and(|(digest, _)| digest.to_string() == source.digest) {
                    continue;
                }
                // The whole old path, so that `..` in the file stays below this folder.
                let inside = place.strip_prefix("/").unwrap_or(place);
                let target = folder.join("named").join(index.to_string()).join(inside);
                named.insert(PathBuf::from(&source.path), target.clone());
                target
            }
        };
        runtime.block_on(copy_out(store, source, &target))?;
    }
    if let Some(revision) = &run.revision {
        std::fs::write(workflow.join(crate::repository::MARKER), revision)
            .map_err(|error| Failure::setup(error.to_string()))?;
    }
    let inside = Path::new(&run.workflow)
        .strip_prefix(workflow_folder)
        .unwrap_or(Path::new(""));
    repeated.target = Some(workflow.join(inside));
    let moved = |path: &PathBuf| named.get(path).cloned().unwrap_or_else(|| path.clone());
    // A config of the workflow is the restored one there, beside the files that it includes.
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let root = real(Path::new(workflow_folder));
    let restored = |path: &PathBuf| {
        let place = real(path.parent()?).join(path.file_name()?);
        let copy = workflow.join(place.strip_prefix(&root).ok()?);
        copy.is_file().then_some(copy)
    };
    repeated.config_folder = (run.launch.as_ref()).and_then(|launch| {
        real(Path::new(launch))
            .strip_prefix(&root)
            .ok()
            .map(|at| workflow.join(at))
    });
    let configs = repeated.configs.iter();
    repeated.configs = configs
        .map(|path| restored(path).unwrap_or_else(|| moved(path)))
        .collect();
    if let Some(copy) = repeated.inputs.as_ref().and_then(|path| named.get(path)) {
        let text = std::fs::read_to_string(copy).unwrap_or_default();
        let old = repeated.inputs.as_ref().and_then(|path| path.parent());
        if let (Ok(mut value), Some(old), Some(new)) =
            (cwl_runtime::Value::parse(&text), old, copy.parent())
        {
            link_data(&value, old, new)
                .and_then(|()| name_folders(&mut value, old, copy))
                .map_err(|error| Failure::setup(error.to_string()))?;
        }
    }
    repeated.inputs = repeated.inputs.as_ref().map(moved);
    eprintln!(
        "uwe: the repeat runs the workflow as run {} had it, restored from the store into {}",
        run.id,
        workflow.display()
    );
    Ok(())
}

/// Links the files and folders that the values of an inputs file name from its `old` folder,
/// where they still are, into the `new` folder of its restored copy.
fn link_data(value: &cwl_runtime::Value, old: &Path, new: &Path) -> std::io::Result<()> {
    use cwl_runtime::Value;
    match value {
        Value::String(text) if Path::new(text).is_relative() => {
            // Up to the first name after `..` parts, so that a folder is linked whole.
            let parts = || Path::new(text).components();
            let name = parts().position(|part| matches!(part, std::path::Component::Normal(_)));
            let place: PathBuf = parts().take(name.map_or(0, |name| name + 1)).collect();
            let (data, link) = (old.join(&place), new.join(&place));
            match name.is_some() && data.exists() && link.symlink_metadata().is_err() {
                true => std::os::unix::fs::symlink(data, link),
                false => Ok(()),
            }
        }
        Value::List(items) => items.iter().try_for_each(|item| link_data(item, old, new)),
        Value::Map(fields) => (fields.values()).try_for_each(|item| link_data(item, old, new)),
        _ => Ok(()),
    }
}

/// Names the folders around an inputs file, like `.`, by their old places in its restored `copy`,
/// as a link in the new folder cannot stand for the folder itself.
fn name_folders(value: &mut cwl_runtime::Value, old: &Path, copy: &Path) -> std::io::Result<()> {
    use cwl_runtime::{Value, files};
    let base = format!("{}/", cwl_parser::iri::file_url(old));
    let own = cwl_parser::iri::file_path(&files::resolve_uri(&base, "."));
    let mut named = false;
    files::visit_files(value, &mut |object| {
        let key = match object.contains_key("location") {
            true => "location",
            false => "path",
        };
        let Some(text) = object.get(key).and_then(Value::as_str) else {
            return;
        };
        let uri = files::resolve_uri(&base, text);
        let around = cwl_parser::iri::file_path(&uri)
            .is_some_and(|folder| own.as_ref().is_some_and(|own| own.starts_with(folder)));
        if around {
            // A location is a URI, a path is none.
            let place = match key {
                "location" => uri,
                _ => old.join(text).to_string_lossy().into_owned(),
            };
            object.insert(key.into(), Value::String(place));
            named = true;
        }
    });
    match named {
        true => std::fs::write(copy, value.to_json()),
        false => Ok(()),
    }
}

/// Writes a file that the store keeps by its digest to `target`.
async fn copy_out(store: &Store, source: &Source, target: &Path) -> Result<(), Failure> {
    let failed = |error: String| {
        failure(format!(
            "uwe: cannot restore {} from the store: {error}",
            source.path
        ))
    };
    let digest: Digest = (source.digest.parse()).map_err(|_| failed("no valid digest".into()))?;
    let bytes = store
        .get_content(&digest)
        .await
        .map_err(|e| failed(e.to_string()))?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|error| failed(error.to_string()))?;
    }
    std::fs::write(target, &bytes).map_err(|error| failed(error.to_string()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        target,
        std::fs::Permissions::from_mode(if source.executable { 0o755 } else { 0o644 }),
    )
    .map_err(|error| failed(error.to_string()))
}

/// The images of the run that ran at a digest, by the names that tasks gave them.
fn images(database: &Database, run: &Run) -> Result<HashMap<String, String>, Failure> {
    let images = database.images(&run.id).map_err(broken)?;
    Ok((images.into_iter())
        .filter(|image| task_model::conda_image(&image.named) || image.pinned())
        .map(|image| (image.named, image.ran))
        .collect())
}

/// The remote files of the run as copies of what it read, where its store keeps them. A file
/// that the store does not keep is read again from its address.
fn remote_files(
    database: &Database,
    run: &Run,
    store: Option<&Store>,
    folder: &Path,
) -> Result<Vec<Fetched>, Failure> {
    let files = database.remote_files(&run.id).map_err(broken)?;
    let runtime = runtime()?;
    let mut pinned = Vec::new();
    for file in files {
        let copy = match store {
            Some(store) => runtime.block_on(kept_copy(store, &file.digest, folder)),
            None => None,
        };
        let Some(copy) = copy else {
            tracing::warn!(
                "uwe: the store does not keep {} as run {} read it; the repeat reads \
                 it again from its address",
                file.address,
                run.id
            );
            continue;
        };
        pinned.push(Fetched {
            address: file.address,
            copy,
            digest: file.digest,
            size: file.size,
            time: UNIX_EPOCH + Duration::from_millis(u64::try_from(file.fetched).unwrap_or(0)),
            version: file.version,
        });
    }
    Ok(pinned)
}

/// A local copy of content that the store keeps: the file of a local store itself, else a copy
/// in `folder`. `None` when the store does not have it.
pub async fn kept_copy(store: &Store, digest: &str, folder: &Path) -> Option<PathBuf> {
    let digest: Digest = digest.parse().ok()?;
    if !store.has_content(&digest).await.ok()? {
        return None;
    }
    let location = layout::content(&digest);
    if let Some(path) = store.local_file(&location).await.ok()? {
        return Some(path);
    }
    let copy = folder.join("remote").join(digest.hex());
    std::fs::create_dir_all(copy.parent()?).ok()?;
    store.materialize_content(&digest, &copy).await.ok()?;
    Some(copy)
}

/// Whether the repeat made the same outputs as the run, step by step.
fn compared(run: &Run, repeat: &str, differences: &[run_database::StepDifference]) -> String {
    if differences.is_empty() {
        return format!(
            "uwe: repeat {repeat} made the same outputs as run {} in every step\n",
            run.id
        );
    }
    let mut text = format!(
        "uwe: repeat {repeat} differs from run {} in {} of its steps:\n",
        run.id,
        differences.len()
    );
    for difference in differences {
        let outputs = match difference.outputs.as_slice() {
            [] => String::new(),
            paths => format!(": other bytes in {}", paths.join(", ")),
        };
        text.push_str(&format!("  {}{outputs}\n", difference.step));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use run_database::RunStart;
    use workflow_graph::{Language, Outcome, Task, TaskId};

    #[test]
    fn restorations_stay_independent() {
        let root = tempfile::tempdir().expect("a folder");
        let first = restoration_folder(root.path(), "original")
            .unwrap_or_else(|error| panic!("{}", error.message));
        std::fs::write(first.join("main.nf"), "original workflow").expect("writes");
        let second = restoration_folder(root.path(), "original")
            .unwrap_or_else(|error| panic!("{}", error.message));
        std::fs::write(second.join("main.nf"), "other workflow").expect("writes");
        assert_ne!(first, second);
        assert_eq!(
            std::fs::read_to_string(first.join("main.nf")).expect("reads"),
            "original workflow"
        );
    }

    #[test]
    fn restores_repository_revision() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::local(&root.path().join("store")).unwrap();
        let runtime = runtime().unwrap();
        let mut sources = Vec::new();
        for (name, text) in [
            ("main.nf", "workflow {}"),
            (".settings", "kept"),
            ("helper", "#!/bin/sh\nprintf restored"),
        ] {
            let path = root.path().join(name);
            std::fs::write(&path, text).unwrap();
            let (digest, size) = runtime.block_on(store.put_file(&path)).unwrap();
            sources.push(Source {
                kind: SourceKind::Workflow,
                path: name.into(),
                digest: digest.to_string(),
                size,
                executable: name == "helper",
            });
        }
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let database = Database::open(&root.path().join("runs.sqlite")).unwrap();
        let start = RunStart {
            id: "original".into(),
            resumes: None,
            workflow: "/old/pipeline".into(),
            language: Language::Nextflow,
            revision: Some(commit.into()),
            arguments: vec!["run".into()],
            parameters: Vec::new(),
            executor: "local".into(),
            simulated: false,
            store: Some(root.path().join("store").to_string_lossy().into_owned()),
            program: None,
            launch: None,
            workflow_folder: Some("/old/pipeline".into()),
            repeats: None,
        };
        let mut recorder = database.record(&start).unwrap();
        recorder.sources(&sources);
        recorder.close().unwrap();
        let database = Database::open(&root.path().join("runs.sqlite")).unwrap();
        let run = database.run("original").unwrap().unwrap();
        let mut arguments = Arguments::default();
        restore(
            &database,
            &run,
            Some(&store),
            &root.path().join("restored"),
            &mut arguments,
        )
        .unwrap();
        let target = arguments.target.as_ref().unwrap();
        assert_eq!(crate::revision::revision(target).as_deref(), Some(commit));
        let restored = runtime.block_on(crate::sources::collect(target, &arguments));
        assert_eq!(restored.files.len(), 3);
        assert!(
            restored
                .files
                .iter()
                .any(|source| source.path == "helper" && source.executable)
        );
        let output = std::process::Command::new(target.join("helper"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"restored");
        assert!(
            restored
                .files
                .iter()
                .any(|source| source.path == ".settings")
        );
        assert!(
            !restored
                .files
                .iter()
                .any(|source| source.path == crate::repository::MARKER)
        );
    }

    /// An inputs file names its data by paths that start beside it, where the data still is.
    #[test]
    fn repeats_relative_inputs() {
        let wdl = "version 1.1\ntask show {\n  input {\n    File reads\n    File more\n    String text\n  }\n  command <<< cat ~{reads} ~{more} >>>\n}\n";
        let cwl = "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: cat\ninputs:\n  reads: File\n  more: File\n  text: string\n  here: Directory\n  above: Directory\n  own: Directory\noutputs: []\n";
        let named = r#"{"reads": "reads.txt", "more": "../data/more.txt", "text": "reads.txt"}"#;
        let job = "reads: {class: File, path: reads.txt}\nmore: {class: File, location: ../data/more.txt}\ntext: reads.txt\nhere: {class: Directory, location: .}\nabove: {class: Directory, path: ../}\nown: {class: Directory, location: ../inputs}\n";
        let mut wrong = Vec::new();
        for (language, name, workflow, inputs) in [
            (Language::Wdl, "show.wdl", wdl, named),
            (Language::Cwl, "show.cwl", cwl, job),
        ] {
            for changed in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let study = root.path().join("study");
                for (path, text) in [
                    (name, workflow),
                    ("inputs/run.yaml", inputs),
                    ("inputs/reads.txt", "reads"),
                    ("inputs/beside.txt", "beside"),
                    ("data/more.txt", "more"),
                ] {
                    let path = study.join(path);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, text).unwrap();
                }
                let given = study.join("inputs/run.yaml");
                let arguments = Arguments {
                    inputs: Some(given.clone()),
                    executor: Some("local".into()),
                    database: Some(root.path().join("runs.sqlite")),
                    cache_folder: Some(root.path().join("cache")),
                    ..Arguments::default()
                };
                let runtime = runtime().unwrap();
                let store = Store::local(&root.path().join("store")).unwrap();
                let sources =
                    runtime.block_on(crate::sources::collect(&study.join(name), &arguments));
                runtime
                    .block_on(crate::sources::keep(&store, &sources))
                    .unwrap();
                let start = RunStart {
                    id: "original".into(),
                    resumes: None,
                    workflow: study.join(name).to_string_lossy().into_owned(),
                    language,
                    revision: None,
                    arguments: vec!["run".into()],
                    parameters: Vec::new(),
                    executor: "local".into(),
                    simulated: false,
                    store: Some(root.path().join("store").to_string_lossy().into_owned()),
                    program: None,
                    launch: None,
                    workflow_folder: Some(study.to_string_lossy().into_owned()),
                    repeats: None,
                };
                let database = Database::open(&root.path().join("runs.sqlite")).unwrap();
                let mut recorder = database.record(&start).unwrap();
                recorder.sources(&sources.files);
                recorder.close().unwrap();
                let database = Database::open(&root.path().join("runs.sqlite")).unwrap();
                let run = database.run("original").unwrap().unwrap();
                std::fs::write(study.join(name), "changed").unwrap();
                if changed {
                    std::fs::write(&given, "changed").unwrap();
                }
                let mut repeated = arguments.clone();
                let restored = root.path().join("restored");
                restore(&database, &run, Some(&store), &restored, &mut repeated)
                    .unwrap_or_else(|error| panic!("{}", error.message));
                let _scope = crate::run::support::CacheScope::new(false);
                crate::use_cache_folder(root.path().join("cache"));
                let mut setup = Setup::default();
                setup.use_folders(&repeated);
                let target = repeated.target.clone().unwrap();
                let compiled =
                    crate::lower::document(&target, language, &repeated, &setup, "repeat")
                        .unwrap_or_else(|error| panic!("{}", error.message));
                let repeated = Arguments {
                    inputs: compiled.inputs.or(repeated.inputs),
                    ..repeated
                };
                let launch = crate::launch(&repeated, &setup, compiled.path.clone());
                let cancel = workflow_graph::CancellationToken::new();
                let mut driver = crate::driver(
                    Language::Wir,
                    &launch,
                    "repeat",
                    true,
                    &repeated,
                    &setup,
                    &cancel,
                )
                .unwrap_or_else(|error| panic!("{}", error.message));
                let values = driver.inputs().unwrap().unwrap().values;
                let read = |input: &str| {
                    let place = values[input].as_str().unwrap_or_default();
                    std::fs::read_to_string(place).unwrap_or_default()
                };
                let found = (read("reads"), read("more"), values["text"].clone());
                // The folders around the inputs file are the old ones, however it names them.
                let inside = |input: &str, name: &str| {
                    let folder = values[input].as_str().unwrap_or_default();
                    std::fs::read_to_string(Path::new(folder).join(name)).unwrap_or_default()
                };
                let folders = language != Language::Cwl
                    || inside("here", "beside.txt") == "beside"
                        && inside("own", "beside.txt") == "beside"
                        && inside("above", "inputs/beside.txt") == "beside";
                if found != ("reads".into(), "more".into(), "reads.txt".into()) || !folders {
                    wrong.push(format!("{name}, changed: {changed}, {values}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A named config of the workflow includes the files that the run had beside it.
    #[test]
    fn repeats_included_configs() {
        let mut wrong = Vec::new();
        for changed in [&["params.config"][..], &["params.config", "custom.config"]] {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("project");
            std::fs::create_dir(&project).unwrap();
            for (name, text) in [
                (
                    "main.nf",
                    "workflow { println \"which ${params.which}\" }\n",
                ),
                ("custom.config", "includeConfig 'params.config'\n"),
                ("params.config", "params.which = 'then'\n"),
            ] {
                std::fs::write(project.join(name), text).unwrap();
            }
            let target = project.join("main.nf");
            let mut repeated = Arguments {
                configs: vec![project.join("custom.config")],
                database: Some(root.path().join("runs.sqlite")),
                cache_folder: Some(root.path().join("cache")),
                ..Arguments::default()
            };
            let runtime = runtime().unwrap();
            let store = Store::local(&root.path().join("store")).unwrap();
            let sources = runtime.block_on(crate::sources::collect(&target, &repeated));
            let kept = runtime.block_on(crate::sources::keep(&store, &sources));
            kept.unwrap();
            let start = RunStart {
                id: "original".into(),
                resumes: None,
                workflow: target.to_string_lossy().into_owned(),
                language: Language::Nextflow,
                revision: None,
                arguments: vec!["run".into()],
                parameters: Vec::new(),
                executor: "local".into(),
                simulated: false,
                store: Some(root.path().join("store").to_string_lossy().into_owned()),
                program: None,
                launch: Some(project.to_string_lossy().into_owned()),
                workflow_folder: Some(sources.folder.to_string_lossy().into_owned()),
                repeats: None,
            };
            let path = root.path().join("runs.sqlite");
            let mut recorder = Database::open(&path).unwrap().record(&start).unwrap();
            recorder.sources(&sources.files);
            recorder.close().unwrap();
            let database = Database::open(&path).unwrap();
            let run = database.run("original").unwrap().unwrap();
            for name in changed {
                std::fs::write(project.join(name), "params.which = 'now'\n").unwrap();
            }
            let restored = root.path().join("restored");
            restore(&database, &run, Some(&store), &restored, &mut repeated)
                .unwrap_or_else(|error| panic!("{}", error.message));
            // The run started in the project, whose config is the restored one, too.
            assert_eq!(repeated.config_folder, Some(restored.join("workflow")));
            let _scope = crate::run::support::CacheScope::new(false);
            crate::use_cache_folder(root.path().join("cache"));
            let mut setup = Setup::default();
            setup.use_folders(&repeated);
            let target = repeated.target.clone().unwrap();
            let compiled =
                crate::lower::document(&target, Language::Nextflow, &repeated, &setup, "repeat");
            let text = match compiled {
                Ok(compiled) => std::fs::read_to_string(&compiled.path).unwrap(),
                Err(error) => error.message,
            };
            if !text.contains("which then") {
                let shown = text.lines().find(|line| line.contains("which "));
                let shown = shown.unwrap_or(&text);
                wrong.push(format!("{changed:?}: {:?}: {shown}", repeated.configs));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn preserves_conda_markers() {
        let root = tempfile::tempdir().expect("a folder");
        let database_path = root.path().join("runs.sqlite");
        let start = RunStart {
            id: "original".into(),
            resumes: None,
            workflow: "/work/Snakefile".into(),
            language: Language::Snakemake,
            revision: None,
            arguments: vec!["run".into()],
            parameters: Vec::new(),
            executor: "local".into(),
            simulated: false,
            store: Some("/store".into()),
            program: None,
            launch: Some("/work".into()),
            workflow_folder: Some("/work".into()),
            repeats: None,
        };
        let database = Database::open(&database_path).expect("opens");
        let mut recorder = database.record(&start).expect("records");
        let local = format!("sha256:{}", "a".repeat(64));
        for (id, named, ran) in [
            (1, "conda-env:/work/env.yaml", local.as_str()),
            (2, "registry/image:latest", "registry/image:latest"),
        ] {
            let task = Task {
                id: TaskId(id),
                image: Some(named.into()),
                command: vec!["true".into()],
                ..Task::default()
            };
            recorder.requested(&task, &[]);
            recorder.started(task.id, 1);
            recorder.finished(
                &Outcome {
                    id: task.id,
                    exit_code: 0,
                    image: Some(ran.into()),
                    accepted: Some(true),
                    ..Outcome::default()
                },
                1,
                false,
            );
        }
        recorder.close().expect("closes");
        let database = Database::open(&database_path).expect("opens again");
        let run = database.run("original").expect("reads").expect("a run");

        assert_eq!(
            images(&database, &run).unwrap_or_else(|error| panic!("{}", error.message)),
            [("conda-env:/work/env.yaml".into(), local),].into()
        );
    }
}
