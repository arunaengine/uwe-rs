//! Describes, checks and starts the workflows of the launcher, and starts recorded runs again.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use run_page::{Described, LaunchRequest, Profiles, Refusal, ResumeFrom, RunStarted};
use serde_json::{Map, Value, json};

use super::Backend;
use crate::Resume;
use crate::application::Policy;
use crate::arguments::Arguments;
use crate::forms::Form;
use crate::revision;
use crate::run::{RunRequest, Settings};
use crate::setup::Defaults;

/// A text that is given and not empty.
fn given(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.trim().is_empty())
}

impl Backend {
    /// The settings of a run of `request`, with the config, database and store of the server.
    fn settings(&self, request: &LaunchRequest) -> Result<Settings, Refusal> {
        let target = given(&request.target);
        let preset = given(&request.preset);
        if target.is_none() && preset.is_none() {
            return Err(Refusal::invalid(
                "give a workflow, a path or address, or a preset",
            ));
        }
        let mut settings = Settings::new(target.unwrap_or_default());
        settings.preset = preset.map(str::to_owned);
        settings.revision = given(&request.revision).map(str::to_owned);
        settings.config_file.clone_from(&self.options.config_file);
        settings.database = Some(self.options.database.clone());
        settings.store.clone_from(&self.options.store);
        settings.run_store.clone_from(&self.options.run_store);
        settings.cache_folder.clone_from(&self.options.cache_folder);
        settings.setup = self.options.setup.as_ref().map(|make| make());
        if let Some(name) = given(&request.language) {
            let language = crate::arguments::language(name)
                .ok_or_else(|| Refusal::invalid(format!("uwe runs no language {name}")))?;
            settings.language = Some(language);
        }
        settings.profiles = (request.profile.as_ref())
            .map(Profiles::names)
            .unwrap_or_default();
        settings
            .targets
            .extend(given(&request.entry).map(str::to_owned));
        match request.parameters.is_empty() {
            true => settings.inputs = request.values.clone().map(Value::Object),
            false => settings.parameters.clone_from(&request.parameters),
        }
        if let Some(executor) = given(&request.executor) {
            if !crate::setup::EXECUTORS.contains(&executor) {
                return Err(Refusal::invalid(format!("uwe has no executor {executor}")));
            }
            settings.executor = Some(executor.to_owned());
        }
        settings.resume = match request.resume.as_ref().and_then(ResumeFrom::run) {
            None => None,
            Some(None) => Some(Resume::Last),
            Some(Some(run)) => Some(Resume::Run(run.to_owned())),
        };
        if request.no_network == Some(true) {
            settings.network = Some(task_runner::NetworkRule {
                none_by_default: true,
                allowed_steps: Vec::new(),
            });
        }
        settings.cache = request.no_cache != Some(true);
        settings.default_image = given(&request.default_image).map(str::to_owned);
        settings.output_dir = given(&request.output_dir).map(Into::into);
        // The run may write its output folder, so an isolated one names only a folder that
        // it may write already.
        let isolation = settings
            .setup
            .as_ref()
            .and_then(|setup| setup.isolation.as_ref());
        if let (Some(folder), Some(isolation)) = (&settings.output_dir, isolation) {
            let roots: Vec<PathBuf> = (isolation.roots.iter().cloned())
                .chain(isolation.launch.clone())
                .collect();
            if !super::contained(folder, &roots) {
                return Err(Refusal::invalid(
                    "the output folder must be inside a folder that this server lets runs write",
                ));
            }
        }
        Ok(settings)
    }
}

/// The language, the input form, the support report and the outputs of a workflow, from one
/// preparation of the workflow. A form that cannot be made is `None`, with why.
pub(super) async fn describe(
    backend: &Backend,
    request: &LaunchRequest,
) -> Result<Described, Refusal> {
    let overview = RunRequest::new(backend.settings(request)?).overview().await;
    let (description, support) = overview.map_err(|failure| Refusal::failed(failure.message))?;
    let language = description.language.to_string();
    let outputs = json!(description.outputs);
    let (form, form_error) = match Form::new(description, Policy::Strict) {
        Ok(form) => (Some(json!(form.response())), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let (editable, executor) = defaults(backend, request);
    Ok(Described {
        language,
        form,
        form_error,
        support: Some(json!(support)),
        support_error: None,
        outputs,
        editable,
        executor,
    })
}

/// The inputs that a run of `request` may set, `None` for all, and the executor that it uses
/// when it names none: those of its preset, else the default of the config file. A preset
/// that cannot be read lets a run set none of its inputs.
fn defaults(backend: &Backend, request: &LaunchRequest) -> (Option<Vec<String>>, Option<String>) {
    let config = backend.options.config_file.as_deref();
    if let Some(name) = given(&request.preset) {
        let catalogue = crate::catalogue::Catalogue::load(config).ok();
        return match catalogue.and_then(|catalogue| catalogue.editable(name)) {
            Some((editable, executor)) => (Some(editable), executor),
            None => (Some(Vec::new()), None),
        };
    }
    let arguments = crate::arguments::Arguments {
        config_file: config.map(Path::to_owned),
        ..crate::arguments::Arguments::default()
    };
    let configured = crate::setup::Defaults::load(&arguments).ok();
    let executor = configured.and_then(|defaults| defaults.executor);
    (None, executor.or_else(|| Some("local".into())))
}

/// Checks the values of `request` against the form of its workflow, without starting a task.
pub(super) async fn validate(backend: &Backend, request: &LaunchRequest) -> Result<Value, Refusal> {
    let described = RunRequest::new(backend.settings(request)?).describe().await;
    let description = described.map_err(|failure| Refusal::failed(failure.message))?;
    let form =
        Form::new(description, Policy::Strict).map_err(|e| Refusal::failed(e.to_string()))?;
    let values = Value::Object(request.values.clone().unwrap_or_default());
    Ok(json!(form.validate_response(values)))
}

/// Starts a run of `request` on a thread of the backend. It answers once the run is in the run
/// store, or with why it failed before; the request stays with the run for WES.
pub(super) async fn launch(
    backend: &Backend,
    request: LaunchRequest,
) -> Result<RunStarted, Refusal> {
    let mut settings = backend.settings(&request)?;
    if let Some(allowed) = &request.allowed {
        settings.resume = match settings.resume.take() {
            Some(Resume::Run(run)) if !allowed.contains(&run) => {
                return Err(Refusal::missing("no authorized run"));
            }
            Some(Resume::Last) => last_allowed(backend, allowed, &request).await?,
            resume => resume,
        };
    }
    let run = crate::run_id();
    settings.run_id = Some(run.clone());
    let limit = backend.options.run_limit;
    let admitted = backend.registry.admit(&run, request, limit)?;
    settings.cancel = admitted.cancel;
    settings.listener = Some(admitted.listener);
    settings.print_sink = Some(admitted.sink);
    let ending = backend.registry.ending(&run);
    let thread = std::thread::Builder::new()
        .name("uwe-studio-run".into())
        .spawn(move || {
            let error = match RunRequest::new(settings).run_blocking() {
                Ok(ran) => ran.execution.error.map(|error| error.to_string()),
                Err(failure) => Some(failure.message),
            };
            ending.finish(error);
        });
    // A thread that does not start drops its guard, which records the end of the run.
    let thread =
        thread.map_err(|error| Refusal::failed(format!("the run cannot start: {error}")))?;
    backend.registry.keep(&run, thread);
    match admitted.started.await {
        Ok(Err(message)) => Err(Refusal::failed(message)),
        Ok(Ok(())) | Err(_) => Ok(RunStarted::running(run)),
    }
}

/// Starts a run again: with the request that started it in this server, else with the
/// workflow, values, executor and options that the run store recorded. The fields of
/// `changes`, like `executor`, replace those of the run.
pub(super) async fn repeat(
    backend: &Backend,
    run: &str,
    changes: LaunchRequest,
) -> Result<RunStarted, Refusal> {
    let request = match backend.registry.launched(run) {
        Some(launched) => {
            let (store, id) = (backend.store()?, run.to_owned());
            let found = tokio::task::spawn_blocking(move || store.run(&id)).await;
            let found = found.map_err(|error| Refusal::failed(error.to_string()))?;
            match found.map_err(|error| Refusal::failed(error.to_string()))? {
                Some(run) => {
                    same_commit(&run, Path::new(&run.workflow))?;
                    at_commit(launched.request, &run)
                }
                None => launched.request,
            }
        }
        None => recorded(backend, run).await?,
    };
    let request = LaunchRequest {
        wes: None,
        resume: None,
        ..request
    };
    launch(backend, request.changed(changes)).await
}

/// The last run of the workflow of `request` among the runs that a page for some runs may
/// resume, as `-resume` without a run would take it; `None` starts the run anew.
async fn last_allowed(
    backend: &Backend,
    allowed: &BTreeSet<String>,
    request: &LaunchRequest,
) -> Result<Option<Resume>, Refusal> {
    let Some(target) = given(&request.target) else {
        return Ok(None);
    };
    let workflow = match target.contains("://") {
        true => target.to_owned(),
        false => (std::path::absolute(target).map(|path| path.to_string_lossy().into_owned()))
            .unwrap_or_else(|_| target.to_owned()),
    };
    let simulated = given(&request.executor) == Some("simulator");
    let (store, allowed) = (backend.store()?, allowed.clone());
    let found = tokio::task::spawn_blocking(move || {
        let mut runs = Vec::new();
        for id in &allowed {
            runs.extend(store.run(id)?);
        }
        Ok::<_, run_database::DatabaseError>(runs)
    });
    let runs = (found
        .await
        .map_err(|error| Refusal::failed(error.to_string()))?)
    .map_err(|error| Refusal::failed(error.to_string()))?;
    let last = (runs.into_iter())
        .filter(|run| run.workflow == workflow && run.replays.is_none() && run.state != "running")
        .filter(|run| simulated || !run.simulated)
        .max_by(|a, b| a.started.cmp(&b.started).then_with(|| a.id.cmp(&b.id)));
    Ok(last.map(|run| Resume::Run(run.id)))
}

/// A launch request of a recorded run.
async fn recorded(backend: &Backend, id: &str) -> Result<LaunchRequest, Refusal> {
    let store = backend.store()?;
    let owned = id.to_owned();
    let found = tokio::task::spawn_blocking(move || {
        let run = store.run(&owned)?;
        let inputs = store.run_inputs(&owned)?;
        Ok::<_, run_database::DatabaseError>((run, inputs))
    })
    .await
    .map_err(|error| Refusal::failed(error.to_string()))?;
    let (run, inputs) = found.map_err(|error| Refusal::failed(error.to_string()))?;
    let run = run.ok_or_else(|| Refusal::missing(format!("no run `{id}`")))?;
    if run.state == "running" {
        return Err(Refusal::failed(format!("run {id} is still running")));
    }
    let target = match (Path::new(&run.workflow).is_relative(), &run.launch) {
        (true, Some(launch)) if !run.workflow.contains("://") => Path::new(launch)
            .join(&run.workflow)
            .to_string_lossy()
            .into_owned(),
        _ => run.workflow.clone(),
    };
    // Repeats once recorded only `uwe repeat <run>`, which tells no option of that run.
    if run.arguments.first().is_some_and(|word| word == "repeat") {
        return Err(Refusal::failed(format!(
            "run {id} did not record its options; repeat it with `uwe repeat {id}`"
        )));
    }
    let given = crate::changes::repeatable(&run)
        .and_then(|()| crate::changes::parsed_arguments(&run))
        .map_err(|failure| Refusal::failed(failure.message))?;
    if let Some(preset) = &given.preset {
        return Err(Refusal::failed(format!(
            "run {id} took values from the preset {preset}; start it with `uwe run -preset \
             {preset}` and the same inputs and options"
        )));
    }
    if given.inputs.is_some() && inputs.is_none() {
        return Err(Refusal::failed(format!(
            "run {id} took its parameters from a file; repeat it with `uwe repeat {id}`"
        )));
    }
    if let Some(option) = unkept(&given, &configured(backend)?) {
        return Err(Refusal::failed(format!(
            "a repeat from this page would lose `{option}` of run {id}; use `uwe repeat {id}`"
        )));
    }
    // The folder that the run started in, when this server works in another one.
    let elsewhere = (run.launch.as_ref().map(PathBuf::from))
        .filter(|launch| std::env::current_dir().is_ok_and(|here| here != *launch));
    // Results that no language and no option gives a place went there, not to the server.
    let placed = ["nextflow", "snakemake"].contains(&run.language.as_str());
    let output_dir = (given.output_dir).or_else(|| elsewhere.clone().filter(|_| !placed));
    // Without typed values the language reads the words of the command line again.
    let parameters = match &inputs {
        Some(_) => Vec::new(),
        None => given.params,
    };
    if let Some(name) = (elsewhere.as_ref()).and_then(|launch| misplaced(&parameters, launch)) {
        return Err(Refusal::failed(format!(
            "the parameter `{name}` of run {id} names a file from the folder that the run started \
             in; repeat it with `uwe repeat {id}`"
        )));
    }
    let local = Path::new(&target).exists();
    same_commit(&run, Path::new(&target))?;
    let executor = match run.simulated {
        true => "simulator",
        false => run.executor.as_str(),
    };
    let values = match inputs.map(|inputs| inputs.values) {
        Some(Value::Object(values)) => values,
        Some(_) => Map::new(),
        None => (run.parameters.into_iter())
            .map(|(name, value)| (name, Value::String(value)))
            .collect(),
    };
    // The options of the run come back as it recorded them, so that a repeat of a run without
    // the network never gets it.
    Ok(LaunchRequest {
        target: Some(target),
        language: Some(run.language),
        // A local workflow takes no revision.
        revision: run.revision.filter(|_| !local),
        executor: (crate::setup::EXECUTORS.contains(&executor)).then(|| executor.to_owned()),
        profile: given.profiles.map(Profiles::List),
        entry: given.targets.into_iter().next(),
        values: Some(values),
        parameters,
        no_network: Some(given.no_network),
        no_cache: Some(given.no_cache),
        default_image: given.default_image,
        output_dir: output_dir.map(|folder| folder.to_string_lossy().into_owned()),
        ..LaunchRequest::default()
    })
}

/// Refuses a workflow on this machine that is at another Git commit than when `run` ran it.
fn same_commit(run: &run_database::Run, target: &Path) -> Result<(), Refusal> {
    let id = &run.id;
    if target.exists() && run.revision.is_some() && revision::revision(target) != run.revision {
        return Err(Refusal::failed(format!(
            "the workflow of run {id} is at another Git commit now; repeat it with `uwe repeat {id}`"
        )));
    }
    Ok(())
}

/// The request with the commit that the run ran, as its branch may name another one by now. A
/// local workflow takes no revision, and a preset names its own.
fn at_commit(request: LaunchRequest, run: &run_database::Run) -> LaunchRequest {
    let remote = given(&request.target).is_some_and(|target| !Path::new(target).exists());
    match &run.revision {
        Some(commit) if remote => LaunchRequest {
            revision: Some(commit.clone()),
            ..request
        },
        _ => request,
    }
}

/// The first of the `parameters` that names a file from the folder `launch`, where a run started,
/// or from that of this server, where the languages would look for it now.
fn misplaced<'a>(parameters: &'a [(String, String)], launch: &Path) -> Option<&'a str> {
    let found = |text: &str| launch.join(text).exists() || Path::new(text).exists();
    (parameters.iter())
        .find(|(_, text)| !text.is_empty() && Path::new(text).is_relative() && found(text))
        .map(|(name, _)| name.as_str())
}

/// The defaults that the config files of the server give each of its runs.
fn configured(backend: &Backend) -> Result<Defaults, Refusal> {
    let options = &backend.options;
    let defaults = match options.setup.as_ref().map(|make| make().config) {
        Some(Some(config)) => Defaults::from_config(&config),
        Some(None) => Ok(Defaults::default()),
        None => Defaults::load(&Arguments {
            config_file: options.config_file.clone(),
            ..Arguments::default()
        }),
    };
    defaults.map_err(|failure| Refusal::failed(failure.message))
}

/// The first option of a recorded run that a launch request has no field for, other than where
/// the run kept its records and showed its progress, and what the server is `configured` for.
fn unkept(given: &Arguments, configured: &Defaults) -> Option<String> {
    let rest = Arguments {
        target: None,
        language: None,
        revision: None,
        latest: false,
        executor: None,
        profiles: None,
        targets: given.targets.iter().skip(1).cloned().collect(),
        params: Vec::new(),
        inputs: None,
        no_network: false,
        no_cache: false,
        default_image: None,
        output_dir: None,
        config_file: None,
        database: None,
        store: None,
        task_seconds: given
            .task_seconds
            .filter(|time| configured.task_seconds != Some(*time)),
        machine_retries: given
            .machine_retries
            .filter(|count| configured.machine_retries != Some(*count)),
        retry_delay_ms: given
            .retry_delay_ms
            .filter(|delay| configured.retry_delay_ms != Some(*delay)),
        graph: None,
        view: None,
        direction: None,
        fold: None,
        format: None,
        report: None,
        page: false,
        address: None,
        port: None,
        ..given.clone()
    };
    crate::record::run_arguments(&rest).into_iter().nth(1)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use run_database::{Change, MemoryStore, RunReader, RunStart, RunStore};

    use super::*;
    use crate::serve::Options;

    /// A studio on `store` whose runs may write only `outputs` below `root`.
    fn backend(root: &Path, store: Arc<MemoryStore>) -> Backend {
        let mut options = Options::new(root.join("runs.sqlite"), root.join("studio"));
        options.run_store = Some(store);
        let writable = root.join("outputs");
        options.setup = Some(Arc::new(move || crate::setup::Setup {
            isolation: Some(crate::hosted::Isolation {
                roots: vec![writable.clone()],
                ..crate::hosted::Isolation::default()
            }),
            ..crate::setup::Setup::default()
        }));
        Backend::new(options)
    }

    fn record(store: &MemoryStore, id: &str, arguments: &[&str]) {
        record_as(store, id, arguments, workflow_graph::Language::Nextflow);
    }

    fn record_as(
        store: &MemoryStore,
        id: &str,
        arguments: &[&str],
        language: workflow_graph::Language,
    ) {
        let start = RunStart {
            id: id.into(),
            resumes: None,
            workflow: "/work/main.nf".into(),
            language,
            revision: None,
            arguments: arguments.iter().map(|word| word.to_string()).collect(),
            parameters: vec![("sample".into(), "x".into())],
            executor: "local".into(),
            simulated: false,
            store: None,
            program: None,
            launch: Some("/work".into()),
            workflow_folder: None,
            repeats: None,
        };
        store.begin(&start).unwrap();
        let ended = Change::Ended {
            error: None,
            stopped: false,
        };
        store.apply(id, ended).unwrap();
    }

    #[test]
    fn keeps_outputs_inside() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("outputs")).unwrap();
        let backend = backend(root.path(), Arc::new(MemoryStore::new().unwrap()));
        let request = |folder: &Path| LaunchRequest {
            target: Some("main.nf".into()),
            output_dir: Some(folder.to_string_lossy().into_owned()),
            ..LaunchRequest::default()
        };
        let inside = root.path().join("outputs/run-1");
        assert!(backend.settings(&request(&inside)).is_ok());
        std::os::unix::fs::symlink(root.path(), root.path().join("outputs/back")).unwrap();
        for outside in [
            root.path().join("elsewhere"),
            root.path().join("outputs/../elsewhere"),
            root.path().join("outputs/back/elsewhere"),
            PathBuf::from("relative"),
        ] {
            let refused = backend.settings(&request(&outside)).err();
            let status = refused.map(|refused| refused.status.as_u16());
            assert_eq!(status, Some(400), "{outside:?}");
        }
    }

    /// The branch of a remote workflow may have moved since the run.
    #[test]
    fn repeats_ran_commit() {
        let store = MemoryStore::new().unwrap();
        record(&store, "ran", &["run", "main.nf"]);
        let mut run = store.run("ran").unwrap().unwrap();
        run.revision = Some("a".repeat(40));
        let revision = |target: Option<&str>| {
            let request = LaunchRequest {
                target: target.map(str::to_owned),
                revision: Some("main".into()),
                ..LaunchRequest::default()
            };
            at_commit(request, &run).revision.unwrap()
        };
        let remote = revision(Some("https://git.example.org/team/pipeline.git"));
        assert_eq!(remote, "a".repeat(40));
        let local = tempfile::tempdir().unwrap();
        assert_eq!(revision(local.path().to_str()), "main");
        assert_eq!(revision(None), "main", "a preset names its own");
    }

    #[test]
    fn repeats_recorded_options() {
        let root = tempfile::tempdir().unwrap();
        let store = Arc::new(MemoryStore::new().unwrap());
        let lines: [&[&str]; 4] = [
            &[
                "run",
                "/work/main.nf",
                "-no-network",
                "-no-cache",
                "-default-image",
                "debian:12",
                "-output-dir",
                "/out",
                "--sample=x",
            ],
            &[
                "run",
                "/work/main.nf",
                "--no-network",
                "--no-cache",
                "--default-image=debian:12",
                "--output-dir",
                "/out",
                "--",
                "--sample",
                "x",
            ],
            &[
                "tool",
                "run",
                "sort",
                "--no-network",
                "-no-cache",
                "--default-image",
                "debian:12",
                "--output-dir=/out",
                "--",
                "--sample=x",
            ],
            &[
                "run",
                "main.nf",
                "-lowered",
                "-uwe-config",
                "/etc/uwe.toml",
                "-database",
                "/data/runs.sqlite",
                "-store",
                "/data/store",
                "-graph",
                "run.svg",
                "-view",
                "steps",
                "-no-network",
                "-no-cache",
                "-default-image",
                "debian:12",
                "-output-dir",
                "/out",
                "--sample",
                "x",
            ],
        ];
        // A line that does not read, one that names only the run it repeats, one whose
        // parameters are in a file, options that a request has no field for, and a replay.
        let refused: [&[&str]; 9] = [
            &["run", "main.nf", "-no-network", "-gone"],
            &["repeat", "offline"],
            &["run", "main.nf", "-inputs", "params.json"],
            &["run", "main.nf", "--until", "align", "--"],
            &["run", "main.nf", "-task-minutes", "30"],
            &["run", "main.nf", "-strict-provenance"],
            &["run", "-preset", "demo", "-inputs", "params.json"],
            &["run", "Snakefile", "one.txt", "two.txt"],
            &["replay", "original", "4", "-executor", "local"],
        ];
        for (index, words) in lines.iter().chain(&refused).enumerate() {
            record(&store, &format!("run-{index}"), words);
        }
        let (run, task) = ("original", 4);
        store
            .apply("run-12", Change::Replays { run, task })
            .unwrap();
        let backend = backend(root.path(), store);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for (index, words) in lines.iter().enumerate() {
            let request = runtime.block_on(recorded(&backend, &format!("run-{index}")));
            let request = request.unwrap();
            assert_eq!(
                (request.no_network, request.no_cache),
                (Some(true), Some(true)),
                "{words:?}"
            );
            assert_eq!(request.default_image.as_deref(), Some("debian:12"));
            assert_eq!(request.output_dir.as_deref(), Some("/out"));
            assert_eq!(request.entry, None, "{words:?}");
            assert_eq!(json!(request.values), json!({"sample": "x"}), "{words:?}");
        }
        for index in lines.len()..lines.len() + refused.len() {
            let request = runtime.block_on(recorded(&backend, &format!("run-{index}")));
            let message = request.err().map(|refusal| refusal.message);
            let message = message.unwrap_or_else(|| panic!("run-{index} is refused"));
            let preset = refused[index - lines.len()].contains(&"-preset");
            assert_eq!(message.contains("-preset demo"), preset, "{message}");
        }
    }

    /// The server may work in another folder than the one that the run started in.
    #[test]
    fn repeats_output_folder() {
        let root = tempfile::tempdir().unwrap();
        let store = Arc::new(MemoryStore::new().unwrap());
        use workflow_graph::Language::{Nextflow, Wdl};
        // Without the option, a pipeline publishes where it says itself.
        let folders: [(_, &[&str], _); 5] = [
            (Nextflow, &["-output-dir", "results"], Some("/work/results")),
            (Nextflow, &["-output-dir", "/out"], Some("/out")),
            (
                Wdl,
                &["-output-dir", "s3://bucket/out"],
                Some("s3://bucket/out"),
            ),
            (Wdl, &[], Some("/work")),
            (Nextflow, &[], None),
        ];
        for (index, (language, option, _)) in folders.iter().enumerate() {
            let words = [&["run", "main"], *option].concat();
            record_as(&store, &format!("run-{index}"), &words, *language);
        }
        let backend = backend(root.path(), store);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let repeated = |index| {
            let request = runtime.block_on(recorded(&backend, &format!("run-{index}")));
            request.unwrap().output_dir
        };
        let found: Vec<_> = (0..folders.len()).map(repeated).collect();
        let expected = folders.map(|(_, _, folder)| folder.map(str::to_owned));
        assert_eq!(found, expected);
    }

    /// A run of the server records the limits that its config file gives every run.
    #[test]
    fn repeats_configured_limits() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("uwe.toml");
        let text = "[executor]\ntask_minutes = 30\n[retry]\nmachine_count = 5\n";
        std::fs::write(&config, text).unwrap();
        let store = Arc::new(MemoryStore::new().unwrap());
        let words = |minutes| {
            [
                "run",
                "main.nf",
                "-task-minutes",
                minutes,
                "-machine-retries",
                "5",
            ]
        };
        record(&store, "configured", &words("30"));
        record(&store, "typed", &words("10"));
        let mut backend = backend(root.path(), store);
        backend.options.setup = Some(Arc::new(move || {
            crate::setup::Setup::from_files(std::slice::from_ref(&config), &Default::default())
                .unwrap()
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert!(runtime.block_on(recorded(&backend, "configured")).is_ok());
        let refusal = runtime.block_on(recorded(&backend, "typed")).err();
        assert!(refusal.unwrap().message.contains("`-task-minutes`"));
    }

    #[test]
    fn resumes_allowed_runs() {
        let root = tempfile::tempdir().unwrap();
        let store = Arc::new(MemoryStore::new().unwrap());
        record(&store, "mine", &["run", "/work/main.nf"]);
        record(&store, "theirs", &["run", "/work/main.nf"]);
        let backend = backend(root.path(), store);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let request = LaunchRequest {
            target: Some("/work/main.nf".into()),
            ..LaunchRequest::default()
        };
        let allowed = BTreeSet::from(["mine".to_owned()]);
        let last = runtime.block_on(last_allowed(&backend, &allowed, &request));
        assert_eq!(last.unwrap(), Some(Resume::Run("mine".into())));
        let unknown = BTreeSet::from(["unknown".to_owned()]);
        let none = runtime.block_on(last_allowed(&backend, &unknown, &request));
        assert_eq!(none.unwrap(), None);
    }
}
