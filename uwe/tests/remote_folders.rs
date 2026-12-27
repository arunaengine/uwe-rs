//! Runs Nextflow processes whose `path` input is a folder of a bucket that a host serves.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use serde_json::json;
use storage::{Details, Entry, Metadata, StorageError, StorageProvider};
use uwe::run::{HostExecutor, HostStorage, Settings};
use uwe::{RunRequest, setup::Setup};

/// The files of a bucket, by their addresses; one that ends with `/` marks an empty folder.
struct Bucket(Mutex<BTreeMap<String, String>>);

impl Bucket {
    fn reef() -> Arc<Bucket> {
        let files = [
            ("s3://reef-files/raw/a.txt", "a"),
            ("s3://reef-files/raw/b c?d#e%20f.txt", "b"),
            ("s3://reef-files/raw/deep/d.txt", "d"),
            ("s3://reef-files/raw/void/", ""),
            ("s3://reef-files/raw.txt", "beside"),
            ("s3://reef-files/empty/", ""),
        ];
        let files = files.map(|(address, text)| (address.to_owned(), text.to_owned()));
        Arc::new(Bucket(Mutex::new(files.into())))
    }
}

impl StorageProvider for Bucket {
    fn name(&self) -> &str {
        "reef"
    }

    fn matches(&self, address: &str) -> bool {
        address.starts_with("s3://")
    }

    fn cache_scope(&self) -> Option<String> {
        Some("reef".into())
    }

    fn stat<'a>(
        &'a self,
        address: &'a str,
    ) -> BoxFuture<'a, Result<Option<Details>, StorageError>> {
        Box::pin(async move {
            let files = self.0.lock().unwrap();
            let file = files.get(address);
            let folder = format!("{}/", address.trim_end_matches('/'));
            let found = file.is_some() || files.keys().any(|key| key.starts_with(&folder));
            Ok(found.then(|| {
                Details::of(Metadata {
                    directory: file.is_none(),
                    modified: None,
                    size: file.map_or(0, |text| text.len() as u64),
                    version: file.cloned(),
                })
            }))
        })
    }

    fn list<'a>(&'a self, address: &'a str) -> BoxFuture<'a, Result<Vec<Entry>, StorageError>> {
        Box::pin(async move {
            let folder = format!("{}/", address.trim_end_matches('/'));
            let files = self.0.lock().unwrap();
            let entries: BTreeMap<String, bool> = (files.keys())
                .filter_map(|key| key.strip_prefix(&folder))
                .filter(|rest| !rest.is_empty())
                .map(|rest| match rest.split_once('/') {
                    Some((name, _)) => (name.to_owned(), true),
                    None => (rest.to_owned(), false),
                })
                .collect();
            Ok(entries
                .into_iter()
                .map(|(name, directory)| Entry { name, directory })
                .collect())
        })
    }

    fn download<'a>(
        &'a self,
        address: &'a str,
        target: &'a Path,
    ) -> BoxFuture<'a, Result<Option<String>, StorageError>> {
        Box::pin(async move {
            let text = self.0.lock().unwrap().get(address).cloned();
            let text = text.ok_or_else(|| StorageError::Missing {
                address: address.to_owned(),
                provider: "reef".into(),
            })?;
            std::fs::write(target, &text).unwrap();
            Ok(Some(text))
        })
    }
}

/// Keeps what each task gets besides its script, by the paths in the task folder: the files
/// with their text, and the folders that are made for it, with a `/` at the end.
struct Keeper {
    scratch: std::path::PathBuf,
    staged: Mutex<Vec<BTreeMap<String, String>>>,
}

impl executor::Backend for Keeper {
    async fn pin(&self, image: &str) -> Result<Option<String>, executor::ExecutorError> {
        Ok(Some(format!("{image}@sha256:{}", "c".repeat(64))))
    }

    async fn run(
        &self,
        job: executor::Job<'_>,
        _cancel: &executor::CancellationToken,
    ) -> Result<executor::Finished, executor::ExecutorError> {
        let mut staged = BTreeMap::new();
        let inputs = job.staging.inputs.iter();
        for input in inputs.filter(|input| !input.path.starts_with(".command")) {
            let text = std::fs::read_to_string(&input.source)?;
            staged.insert(input.path.clone(), text);
        }
        for folder in &job.staging.directories {
            staged.insert(format!("{folder}/"), String::new());
        }
        self.staged.lock().unwrap().push(staged);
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
        std::fs::write(finished.stdout(), "counted\n")?;
        std::fs::write(finished.root.join("control/exit"), "0\n")?;
        Ok(finished)
    }
}

/// Runs a process whose `path` input is `value`, where `params.input` is `address`, and gives
/// the error of the run.
async fn count(
    root: &Path,
    (bucket, keeper): (&Arc<Bucket>, &Arc<Keeper>),
    (value, address): (&str, &str),
    cache: bool,
) -> Option<String> {
    let script = format!(
        "process COUNT {{\n    container 'tool:1'\n    input:\n    path folder\n    output:\n    \
         stdout\n    script:\n    \"ls $folder\"\n}}\n\nworkflow {{ COUNT({value}) }}\n"
    );
    std::fs::write(root.join("main.nf"), script).unwrap();
    let mut settings = Settings::new(root.join("main.nf"));
    settings.host_executor = Some(HostExecutor::new(keeper.clone()));
    settings.host_storage = vec![HostStorage::new(bucket.clone())];
    settings.database = Some(root.join("runs.sqlite"));
    settings.store = Some(root.join("store").to_string_lossy().into_owned());
    settings.cache_folder = Some(root.join("cache"));
    settings.output_dir = Some(root.join("out"));
    settings.setup = Some(Setup::default());
    settings.inputs = Some(json!({"input": address}));
    settings.cache = cache;
    settings.network = Some(task_runner::NetworkRule {
        none_by_default: true,
        ..Default::default()
    });
    settings.print = false;
    let mut request = RunRequest::new(settings);
    request.policy = uwe::application::Policy::Relaxed;
    match request.run().await {
        Ok(run) => run.execution.error.map(|error| error.to_string()),
        Err(failure) => Some(failure.message),
    }
}

fn keeper(root: &Path) -> Arc<Keeper> {
    Arc::new(Keeper {
        scratch: root.join("host"),
        staged: Mutex::default(),
    })
}

fn staged(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    (files.iter())
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect()
}

#[tokio::test]
async fn stages_bucket_folders() {
    let root = tempfile::tempdir().unwrap();
    let hosts = (&Bucket::reef(), &keeper(root.path()));
    let raw = staged(&[
        ("raw/", ""),
        ("raw/a.txt", "a"),
        ("raw/b c?d#e%20f.txt", "b"),
        ("raw/deep/d.txt", "d"),
        ("raw/void/", ""),
    ]);
    for value in [
        "file(params.input)",
        "file(params.input, checkIfExists: true)",
        "Channel.fromPath(params.input)",
        "Channel.fromPath(params.input, type: 'dir')",
    ] {
        for (address, expected) in [
            ("s3://reef-files/raw", &raw),
            ("s3://reef-files/raw/", &raw),
            ("s3://reef-files/empty", &staged(&[("empty/", "")])),
            ("s3://reef-files/raw.txt", &staged(&[("raw.txt", "beside")])),
        ] {
            let failed = count(root.path(), hosts, (value, address), false).await;
            assert_eq!(failed, None, "{value} of {address}");
            let kept = hosts.1.staged.lock().unwrap().pop();
            assert_eq!(kept.as_ref(), Some(expected), "{value} of {address}");
        }
    }
}

#[tokio::test]
async fn reports_absent_folders() {
    let root = tempfile::tempdir().unwrap();
    let hosts = (&Bucket::reef(), &keeper(root.path()));
    for value in ["file(params.input)", "Channel.fromPath(params.input)"] {
        let given = (value, "s3://reef-files/none/");
        let failed = count(root.path(), hosts, given, false).await.unwrap();
        let told = "s3://reef-files/none does not exist (reef)";
        assert!(failed.contains(told), "{value}: {failed}");
    }
    // A web server knows no folders.
    let server = super::common::WebServer::start(&[("/raw/a.txt", "a")]);
    let address = format!("{}/raw", server.address);
    let failed = count(root.path(), hosts, ("file(params.input)", &address), false).await;
    let told = format!("{address} does not exist");
    let failed = failed.unwrap();
    assert!(failed.contains(&told), "{failed}");
    assert!(hosts.1.staged.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reruns_changed_folders() {
    let root = tempfile::tempdir().unwrap();
    let hosts = (&Bucket::reef(), &keeper(root.path()));
    let given = ("file(params.input)", "s3://reef-files/raw");
    for (change, tasks) in [(None, 1), (None, 1), (Some("changed"), 2), (Some("a"), 2)] {
        if let Some(text) = change {
            let mut files = hosts.0.0.lock().unwrap();
            files.insert("s3://reef-files/raw/a.txt".into(), text.into());
        }
        let failed = count(root.path(), hosts, given, true).await;
        assert_eq!(failed, None);
        let kept = hosts.1.staged.lock().unwrap().len();
        assert_eq!(kept, tasks, "tasks that ran after {change:?}");
    }
}
