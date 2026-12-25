//! Workflow submission settings independent of command-line presentation.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use config_file::SecretValues;
use serde_json::{Map, Value};
use workflow_graph::{CancellationToken, Language};

use super::Listener;
use crate::Failure;
use crate::arguments::{Arguments, Resume};
use crate::setup::{Defaults, Setup};

/// Configure with `new` or `default`, then assign the fields needed by the host.
/// Executor credentials and backend configuration belong in `setup`.
#[non_exhaustive]
pub struct Settings {
    pub preset: Option<String>,
    pub hosted: Option<crate::hosted::Hosted>,
    /// Limits what workflow code reaches of the process; a hosted run without it gets
    /// `Isolation::default()`.
    pub isolation: Option<crate::hosted::Isolation>,
    pub strict_provenance: bool,
    pub target: PathBuf,
    /// The tag, branch or commit of a repository `target`, like `-r` of `uwe run`. A local
    /// target or a preset takes none.
    pub revision: Option<String>,
    /// Resolves a remembered branch of a repository `target` again, like `-latest`.
    pub latest: bool,
    pub language: Option<Language>,
    /// Typed input object. Use absolute paths for local file values.
    pub inputs: Option<Value>,
    /// Typed parameters override matching keys in `inputs`.
    pub params: Map<String, Value>,
    pub profiles: Vec<String>,
    pub configs: Vec<PathBuf>,
    /// Optional uwe configuration file, separate from workflow config files.
    pub config_file: Option<PathBuf>,
    /// `None` uses the configured default, then local containers.
    pub executor: Option<String>,
    /// Runs the tasks with a backend of the host instead of a named `executor`, which must
    /// then be `None`. The run records it as the executor `host`.
    pub host_executor: Option<super::HostExecutor>,
    /// Storage providers of the host, like one of `aruna://` addresses, that serve the
    /// addresses they match before the providers of the setup; the first given serves first.
    pub host_storage: Vec<super::HostStorage>,
    /// Keeps the runs in a store of the host, like a database that coordinator replicas
    /// share, instead of the run database file of `database`.
    pub run_store: Option<std::sync::Arc<dyn run_database::RunStore>>,
    /// Keeps the journals of remote jobs in a store of the host instead of the scratch folder,
    /// so that `RunRequest::remote_tasks` finds them from another machine too.
    pub journal_store: Option<std::sync::Arc<dyn executor::JournalStore>>,
    /// Supplied setup skips global configuration loading and defaults.
    pub setup: Option<Setup>,
    pub resume: Option<Resume>,
    /// Reuses and stores cached results when true, the default.
    pub cache: bool,
    /// Steps whose tasks neither reuse nor store cached results, like Nextflow's `cache false`,
    /// as `-no-cache-steps`. A name matches a step by its full name or the last part of it.
    pub no_cache_steps: Vec<String>,
    pub targets: Vec<String>,
    pub until: Vec<String>,
    pub omit_from: Vec<String>,
    pub forcerun: Vec<String>,
    pub forceall: bool,
    pub default_image: Option<String>,
    /// Overrides the network policy from `setup` or configuration files.
    pub network: Option<task_runner::NetworkRule>,
    /// The CPUs and memory that the local tasks of this run share with the other runs that
    /// get the same pool, like `Setup.local_pool`. It wins over that of `setup`.
    pub local_pool: Option<executor::Pool>,
    /// Maximum CPUs per task, at least one; backend allocation may be smaller.
    pub cpus: Option<u32>,
    /// Maximum memory per task, at least 6 MiB, including tasks without a memory request.
    pub memory_bytes: Option<u64>,
    pub max_pending: Option<usize>,
    /// Machine retries, defaulting to configuration or two retries.
    pub retries: Option<u32>,
    /// Initial retry delay, defaulting to configuration or one second.
    pub retry_delay: Option<Duration>,
    /// The time limit of tasks that set none of their own, at least one second; a task's own
    /// time wins. `None` uses `[executor] task_minutes` of the configuration, else no limit.
    pub default_time: Option<Duration>,
    /// Completion cancels a child token and leaves this host token untouched.
    pub cancel: CancellationToken,
    pub output_dir: Option<PathBuf>,
    /// The folder of a Snakemake project folder that the run works in, like Snakemake's
    /// `--directory .test`: in a copy of it in the launch folder, never in the project.
    pub workdir: Option<PathBuf>,
    pub database: Option<PathBuf>,
    /// Local folder or writable storage address for cached results.
    pub store: Option<String>,
    /// The cache trust boundary of a tenant of the host, like `private`, `project:42` or
    /// `public`: runs share cached results only within one namespace. `None` keeps the shared one.
    pub cache_namespace: Option<String>,
    /// The folder of downloads, scratch folders and input digests, like `[cache] folder` of
    /// the config file. Embedded submissions retain their own cache scope.
    pub cache_folder: Option<PathBuf>,
    /// The folder of the journals of the containers that the run starts on this machine, by
    /// which uwe finds and removes those it left. `None` uses `containers` in the cache folder.
    pub journal_folder: Option<PathBuf>,
    /// The run id chosen by the host instead of a new one: 1 to 64 ASCII letters, digits, `-`
    /// or `_`, starting and ending with a letter or digit, and new to the run database.
    pub run_id: Option<String>,
    /// Hears the run and its tasks as they change; see [`Listener`] for what it must do.
    pub listener: Option<Listener>,
    /// Writes to standard output what `uwe run` writes there, like the CWL output object and
    /// what a Nextflow workflow prints. Off by default, so the host keeps its standard output.
    pub print: bool,
    /// Takes what a Nextflow workflow prints, its banner and `log.info` too, instead of
    /// standard error or standard output, with the values of `secrets` as `[secret]`.
    pub print_sink: Option<super::PrintSink>,
    /// Secret values of this run, by the environment variable each stands for, like a
    /// `{ environment = "NAME" }` secret or `UWE_TES_TOKEN`. They win over the environment.
    pub secrets: SecretValues,
    /// The static Linux binary of uwe that the image of the CWL JavaScript helper is made
    /// from, before `UWE_CWL_JS_BINARY` and the running binary, as a host is no uwe binary.
    pub javascript_binary: Option<PathBuf>,
    /// The absolute path of a program that calls [`local_worker_main`](super::local_worker_main)
    /// when its only argument is [`WORKER_ARGUMENT`](super::WORKER_ARGUMENT). On Linux it then
    /// runs CWL JavaScript in a limited process of its own, which needs no container engine.
    pub javascript_worker: Option<PathBuf>,
    /// Images as the workflow names them, like `debian:12`, pinned to a digest, like
    /// `debian@sha256:...`. Tasks run at these digests; the run resolves other images itself.
    pub pinned_images: HashMap<String, String>,
    /// Parameters in the syntax of the command line, which the language reads.
    pub(crate) parameters: Vec<(String, String)>,
    // The CLI retains its input syntax and presentation without exposing them to hosts.
    pub(crate) cli: Option<Arguments>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            preset: None,
            hosted: None,
            isolation: None,
            strict_provenance: false,
            target: PathBuf::new(),
            revision: None,
            latest: false,
            language: None,
            inputs: None,
            params: Map::new(),
            profiles: Vec::new(),
            configs: Vec::new(),
            config_file: None,
            executor: None,
            host_executor: None,
            host_storage: Vec::new(),
            run_store: None,
            journal_store: None,
            setup: None,
            resume: None,
            cache: true,
            no_cache_steps: Vec::new(),
            targets: Vec::new(),
            until: Vec::new(),
            omit_from: Vec::new(),
            forcerun: Vec::new(),
            forceall: false,
            default_image: None,
            network: None,
            local_pool: None,
            cpus: None,
            memory_bytes: None,
            max_pending: None,
            retries: None,
            retry_delay: None,
            default_time: None,
            cancel: CancellationToken::new(),
            output_dir: None,
            workdir: None,
            database: None,
            store: None,
            cache_namespace: None,
            cache_folder: None,
            journal_folder: None,
            run_id: None,
            listener: None,
            print: false,
            print_sink: None,
            secrets: SecretValues::default(),
            javascript_binary: None,
            javascript_worker: None,
            pinned_images: HashMap::new(),
            parameters: Vec::new(),
            cli: None,
        }
    }
}

impl Settings {
    pub fn new(target: impl Into<PathBuf>) -> Self {
        Self {
            target: target.into(),
            ..Self::default()
        }
    }

    pub(crate) fn prepare(
        mut self,
    ) -> Result<(Arguments, Option<Setup>, Option<tempfile::NamedTempFile>), Failure> {
        let cli = self.cli.is_some();
        let preset = self
            .preset
            .take()
            .or_else(|| self.cli.as_ref()?.preset.clone());
        let isolation = (self.isolation.take()).or_else(|| {
            self.hosted
                .as_ref()
                .map(|_| crate::hosted::Isolation::default())
        });
        if let Some(hosted) = &self.hosted {
            let root = hosted.check(preset.as_deref())?;
            for (given, expected) in [
                (&mut self.cache_folder, root.join("cache")),
                (&mut self.database, root.join("runs.sqlite")),
                (&mut self.output_dir, root.join("outputs")),
            ] {
                if given.as_ref().is_some_and(|path| path != &expected) {
                    return Err(Failure::usage(
                        "hosted paths must stay inside the tenant root",
                    ));
                }
                *given = Some(expected);
            }
        }
        if self.cpus == Some(0) || self.memory_bytes.is_some_and(|bytes| bytes < 6 << 20) {
            return Err(Failure::usage(
                "uwe: resource limits require at least one CPU and 6 MiB of memory",
            ));
        }
        if self.default_time.is_some_and(|time| time.is_zero()) {
            return Err(Failure::usage(
                "uwe: the default task time must be at least one second",
            ));
        }
        if self
            .revision
            .as_ref()
            .is_some_and(|revision| revision.is_empty() || revision.starts_with('-'))
        {
            return Err(Failure::usage(
                "uwe: the revision needs a tag, branch or commit",
            ));
        }
        let mut arguments = self.cli.take().unwrap_or_default();
        arguments.preset = preset;
        arguments.params.extend(self.parameters);
        arguments.target = (!self.target.as_os_str().is_empty()).then_some(self.target);
        // The CLI keeps its own `-r` and `-latest` in `cli`.
        arguments.revision = self.revision.or(arguments.revision);
        arguments.latest |= self.latest;
        arguments.language = self.language;
        arguments.profiles = (!self.profiles.is_empty()).then_some(self.profiles);
        arguments.configs = self.configs;
        arguments.config_file = self.config_file;
        arguments.executor = self.executor;
        if self.host_executor.is_some() {
            if arguments.executor.is_some() {
                return Err(Failure::usage(
                    "uwe: set either `executor` or `host_executor`, not both",
                ));
            }
            arguments.executor = Some(super::backend::HOST.into());
            arguments.host_executor = self.host_executor;
        }
        arguments.resume = self.resume;
        arguments.run_store = self.run_store.map(super::context::HostRuns);
        arguments.no_cache = !self.cache;
        arguments.no_cache_steps = self.no_cache_steps;
        arguments.targets = self.targets;
        arguments.until = self.until;
        arguments.omit_from = self.omit_from;
        arguments.forcerun = self.forcerun;
        arguments.forceall = self.forceall;
        arguments.default_image = self.default_image;
        arguments.max_pending = self.max_pending;
        arguments.machine_retries = self.retries;
        arguments.retry_delay_ms = self
            .retry_delay
            .map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX));
        // A part of a second counts as a whole one, so that no limit becomes zero.
        arguments.task_seconds =
            (self.default_time).map(|time| time.as_secs() + u64::from(time.subsec_nanos() > 0));
        arguments.no_print = !self.print;
        arguments.output_dir = self.output_dir;
        arguments.workdir = self.workdir;
        arguments.database = self.database;
        arguments.store = self.store;
        arguments.cache_namespace = self.cache_namespace;
        if let Some(isolation) = &isolation {
            self.secrets
                .limit_environment(isolation.variables.iter().cloned());
        }
        arguments.secrets = self.secrets;
        arguments.print_sink = self.print_sink;
        arguments.javascript_binary = self.javascript_binary.or(arguments.javascript_binary);
        arguments.javascript_worker = self.javascript_worker;
        arguments.embedded = !cli;
        let mut file = if !cli && (self.inputs.is_some() || !self.params.is_empty()) {
            let mut values = self.inputs.unwrap_or_else(|| Value::Object(Map::new()));
            let object = values
                .as_object_mut()
                .ok_or_else(|| Failure::usage("uwe: embedded inputs must be a JSON object"))?;
            object.extend(self.params);
            let file = tempfile::Builder::new()
                .prefix("uwe-inputs-")
                .suffix(".json")
                .tempfile()
                .map_err(|error| Failure::setup(format!("uwe: {error}")))?;
            serde_json::to_writer(file.as_file(), &values)
                .map_err(|error| Failure::setup(format!("uwe: {error}")))?;
            arguments.inputs = Some(file.path().to_owned());
            Some(file)
        } else {
            None
        };
        // A setup from given files names the presets and defaults; the site and user files
        // then stay out.
        let given = (self.setup.as_ref()).and_then(|setup| setup.config.clone());
        let prepared = if arguments.preset.is_some() {
            let catalogue = match given.clone() {
                Some(config) => crate::catalogue::Catalogue::from_config(config)?,
                None => crate::catalogue::Catalogue::load(arguments.config_file.as_deref())?,
            };
            catalogue.prepare(&mut arguments)?
        } else {
            None
        };
        if let (Some(hosted), Some(prepared)) = (&self.hosted, &prepared) {
            let bytes = std::fs::read(prepared.inputs.path())
                .map_err(|error| Failure::setup(format!("uwe: {error}")))?;
            let values = serde_json::from_slice(&bytes)
                .map_err(|error| Failure::setup(format!("uwe: {error}")))?;
            hosted.authorize_values(&values)?;
        }
        if !cli || prepared.is_some() {
            let defaults = match (&given, &self.setup) {
                (Some(config), _) => Some(Defaults::from_config(config)?),
                (None, None) => Some(Defaults::load(&arguments)?),
                (None, Some(_)) => None,
            };
            if let Some(defaults) = defaults {
                defaults.apply("run", &mut arguments)?;
            }
        }
        // The folders go with the arguments of the run; legacy helpers of the command read
        // them from the thread too.
        if let Some(folder) = self.cache_folder {
            arguments.cache_folder = Some(folder.clone());
            crate::use_cache_folder(folder);
        }
        if let Some(folder) = self.journal_folder {
            arguments.journal_folder = Some(folder.clone());
            super::support::use_journal_folder(folder);
        }
        if let Some(prepared) = prepared {
            let setup = match self.setup.take() {
                Some(setup) => setup,
                None => Setup::load(&arguments)?,
            };
            self.setup = Some(Setup {
                references: prepared.references,
                ..setup
            });
            file = Some(prepared.inputs);
        }
        if let Some(hosted) = self.hosted {
            let mut setup = match self.setup.take() {
                Some(setup) => setup,
                None => Setup::load(&arguments)?,
            };
            let backend = arguments.executor.as_deref().unwrap_or("local");
            if (backend == "kubernetes" && setup.executors.kubernetes_staging.credentials)
                || (backend == "slurm" && setup.executors.slurm_staging.credentials)
            {
                return Err(Failure::usage(
                    "hosted tasks require attempt-scoped staging access",
                ));
            }
            if backend == "local"
                && self.local_pool.is_none()
                && setup.local_pool.is_none()
                && (setup.executors.local_cpus.is_none() || setup.executors.local_memory.is_none())
            {
                return Err(Failure::usage(
                    "hosted local execution requires explicit CPU and memory capacity",
                ));
            }
            setup.hosted = true;
            setup.argo_policy = argo_runtime::Policy {
                host_roots: Some(hosted.host_roots),
                volumes: hosted.volumes,
            };
            setup.argo_locks = hosted.locks;
            if let Some(namespace) = hosted.namespace {
                if setup
                    .cluster
                    .as_ref()
                    .is_some_and(|cluster| cluster.namespace() != namespace)
                {
                    return Err(Failure::usage(
                        "hosted cluster namespace differs from its tenant policy",
                    ));
                }
                arguments.kubernetes_namespace = Some(namespace);
            }
            self.setup = Some(setup);
        }
        if let Some(isolation) = isolation {
            let mut setup = match self.setup.take() {
                Some(setup) => setup,
                None => Setup::load(&arguments)?,
            };
            if !isolation.registry_files {
                setup.registry = setup.registry.without_files();
            }
            setup.storage = setup.storage.public_only(&isolation.allowed_hosts);
            setup.isolation = Some(isolation);
            self.setup = Some(setup);
        }
        Ok((arguments, self.setup, file))
    }
}

/// Whether a host-chosen run id is safe in folder names, database keys and URLs: 1 to 64
/// ASCII letters, digits, `-` or `_`, starting and ending with a letter or a digit.
pub(crate) fn check_id(id: &str) -> Result<(), Failure> {
    let edge = |byte: Option<&u8>| byte.is_some_and(u8::is_ascii_alphanumeric);
    let bytes = id.as_bytes();
    if bytes.len() <= 64
        && edge(bytes.first())
        && edge(bytes.last())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(byte))
    {
        return Ok(());
    }
    Err(Failure::usage(format!(
        "uwe: the run id {id:?} is not allowed; use 1 to 64 ASCII letters, digits, `-` or `_`, starting and ending with a letter or digit"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolates_embedded_runs() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let mut settings = Settings::new(root.path().join("main.nf"));
        settings.config_file = Some(config);
        settings.isolation = Some(crate::hosted::Isolation {
            variables: ["PATH".to_owned()].into(),
            ..Default::default()
        });
        let (arguments, setup, _) = settings.prepare().unwrap();
        let setup = setup.expect("an isolated run gets its setup");
        assert!(setup.isolation.is_some());
        // Cargo sets the variable for tests; the host did not allow it.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        assert!(arguments.secrets.variable("CARGO_MANIFEST_DIR").is_none());
        assert!(arguments.secrets.variable("PATH").is_some());
        let registry = format!("{:?}", setup.registry);
        assert!(registry.contains("paths: []"), "{registry}");
    }

    #[test]
    fn confines_input_downloads() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let mut settings = Settings::new(root.path().join("main.nf"));
        settings.config_file = Some(config);
        settings.isolation = Some(crate::hosted::Isolation::default());
        let (_, setup, _) = settings.prepare().unwrap();
        let storage = setup
            .expect("an isolated run gets its setup")
            .storage
            .blocking();
        let downloads = root.path().join("downloads");
        for address in ["http://127.0.0.1:9/a.txt", "http://169.254.169.254/latest"] {
            let refused = storage.fetch(address, &downloads).unwrap_err().to_string();
            assert!(refused.contains("private or local network"), "{refused}");
        }
        assert!(storage.fetch("drs://127.0.0.1/a", &downloads).is_err());
    }

    #[test]
    fn reads_given_presets() {
        let root = tempfile::tempdir().unwrap();
        let (given, other) = (
            root.path().join("given.toml"),
            root.path().join("other.toml"),
        );
        let preset = format!(
            "[workflows.demo]\nsource='team/pipeline'\nrevision='{}'\n",
            "a".repeat(40)
        );
        std::fs::write(&given, preset).unwrap();
        std::fs::write(&other, "").unwrap();
        let setup = Setup::from_files(&[given], &SecretValues::default()).unwrap();
        let settings = Settings {
            preset: Some("demo".into()),
            config_file: Some(other),
            setup: Some(setup),
            ..Settings::default()
        };
        let (arguments, setup, _inputs) = settings.prepare().unwrap();
        assert_eq!(arguments.target, Some(PathBuf::from("team/pipeline")));
        assert_eq!(arguments.revision, Some("a".repeat(40)));
        assert!(setup.and_then(|setup| setup.config).is_some());
    }

    #[test]
    fn applies_given_defaults() {
        let root = tempfile::tempdir().unwrap();
        let (file, cache) = (root.path().join("given.toml"), root.path().join("cache"));
        let text = format!(
            "[executor]\ndefault = 'slurm'\ntask_minutes = 2\n[retry]\nmachine_count = 5\n\
             [cache]\nfolder = '{}'\n",
            cache.display()
        );
        std::fs::write(&file, text).unwrap();
        let _scope = crate::run::support::CacheScope::new(false);
        let setup = Setup::from_files(&[file], &SecretValues::default()).unwrap();
        let settings = Settings {
            setup: Some(setup),
            retries: Some(1),
            ..Settings::new(root.path().join("main.nf"))
        };
        let (arguments, _, _inputs) = settings.prepare().unwrap();
        assert_eq!(arguments.executor.as_deref(), Some("slurm"));
        assert_eq!(arguments.task_seconds, Some(120));
        assert_eq!(
            arguments.machine_retries,
            Some(1),
            "the run's own setting wins"
        );
        assert_eq!(crate::cache_directory(), cache);
        // A setup made otherwise keeps the defaults out, as before.
        let settings = Settings {
            setup: Some(Setup::default()),
            ..Settings::new(root.path().join("main.nf"))
        };
        let (arguments, _, _inputs) = settings.prepare().unwrap();
        assert_eq!(arguments.executor, None);
    }

    #[test]
    fn preserves_preset_defaults() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        for (preset, explicit, expected) in [
            ("", None, "slurm"),
            ("executor='local'\n", None, "local"),
            ("executor='local'\n", Some("simulator"), "simulator"),
        ] {
            std::fs::write(&config, format!(
                "[executor]\ndefault='slurm'\n[workflows.demo]\nsource='team/pipeline'\nrevision='{}'\n{preset}",
                "a".repeat(40)
            )).unwrap();
            let arguments = Arguments {
                preset: Some("demo".into()),
                config_file: Some(config.clone()),
                executor: explicit.map(str::to_owned),
                ..Arguments::default()
            };
            let embedded = Settings {
                preset: arguments.preset.clone(),
                config_file: arguments.config_file.clone(),
                executor: arguments.executor.clone(),
                ..Settings::default()
            };
            for settings in [arguments.run_settings(), embedded] {
                let (resolved, _, _inputs) = settings.prepare().unwrap();
                assert_eq!(resolved.executor.as_deref(), Some(expected));
            }
        }
    }
}
