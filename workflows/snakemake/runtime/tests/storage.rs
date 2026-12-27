//! Checks storage metadata, mapped transfers, default providers, missing inputs and fetched
//! Conda environment files locally.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};

use sha2::Digest;
use snakemake_runtime::{Session, Settings};
use storage::Storage;
use workflow_graph::{Launch, Outcome, OutputFile};

struct Server {
    address: String,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let files = Arc::new(Mutex::new(HashMap::from([
            ("/in".into(), b"input bytes".to_vec()),
            ("/out".into(), b"old output".to_vec()),
            ("/bucket/in".into(), b"input bytes".to_vec()),
        ])));
        let shared = files.clone();
        let thread = std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let words: Vec<_> = first.split_whitespace().collect();
                if words.get(1) == Some(&"/stop") {
                    break;
                }
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let path = words[1];
                let mut files = shared.lock().unwrap();
                if words[0] == "PUT" {
                    let mut bytes = vec![0; length];
                    reader.read_exact(&mut bytes).unwrap();
                    files.insert(path.into(), bytes);
                }
                let listing = path.contains("list-type=");
                let found = files.get(path);
                let status = if found.is_some() || listing {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let bytes = found.map(Vec::as_slice).unwrap_or(if listing {
                    b"<ListBucketResult></ListBucketResult>"
                } else {
                    b""
                });
                let date =
                    if path.ends_with("/in") || found.is_some_and(|bytes| bytes == b"new output") {
                        "Thu, 01 Jan 1970 00:03:20 GMT"
                    } else {
                        "Thu, 01 Jan 1970 00:01:40 GMT"
                    };
                let tag = bytes.iter().fold(0u64, |tag, byte| {
                    tag.wrapping_mul(31).wrapping_add(u64::from(*byte))
                });
                write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"{tag:x}\"\r\nLast-Modified: {date}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
                if words[0] != "HEAD" {
                    stream.write_all(bytes).unwrap();
                }
            }
        });
        Self {
            address,
            files,
            thread: Some(thread),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let mut stream = TcpStream::connect(self.address.trim_start_matches("http://")).unwrap();
        stream.write_all(b"GET /stop HTTP/1.1\r\n\r\n").unwrap();
        self.thread.take().unwrap().join().unwrap();
    }
}

fn launch(root: &std::path::Path, workflow: &str) -> Launch {
    std::fs::write(root.join("Snakefile"), workflow).unwrap();
    Launch {
        target: root.into(),
        scratch: root.join("scratch"),
        ..Launch::default()
    }
}

#[test]
fn checks_remote_times() {
    let server = Server::start();
    let folder = tempfile::tempdir().unwrap();
    let workflow = format!(
        "storage:\n    provider='http'\nrule make:\n    input: storage.http('{}/in')\n    output: storage.http('{}/out')\n    shell: 'cat {{input}} > {{output}}'\n",
        server.address, server.address
    );
    let launch = launch(folder.path(), &workflow);
    let mut session = Session::new(&launch, &Storage::default()).unwrap();
    let tasks = session.start().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].inputs[0].source, format!("{}/in", server.address));
    assert!(!folder.path().join(&tasks[0].inputs[0].path).exists());
    server
        .files
        .lock()
        .unwrap()
        .insert("/out".into(), b"new output".to_vec());
    let mut session = Session::new(&launch, &Storage::default()).unwrap();
    assert!(session.start().unwrap().is_empty());
    server.files.lock().unwrap().remove("/in");
    let mut session = Session::new(&launch, &Storage::default()).unwrap();
    let error = session.start().unwrap_err();
    assert!(error.message.contains("Missing input"), "{error}");
}

/// Snakemake 9.27 protects only the local copy of a `protected()` output in storage, so the
/// output goes to storage and its delivery protects no local path.
#[test]
fn compiles_stored_inputs() {
    // The compile of a real run asks the storage which inputs exist, though it writes no files.
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    let plan = |name: &str| {
        let workflow = format!(
            "rule all:\n    input: storage(\"{}/{name}\")\n    output: \"n.txt\"\n    shell: \"cat {{input}} > {{output}}\"\n",
            server.address
        );
        let run = snakemake_runtime::RunSettings {
            planning: true,
            workdir: Some(root.path().to_owned()),
            ..Default::default()
        };
        let launch = launch(root.path(), &workflow);
        let mut driver =
            snakemake_runtime::spawn_driver(&launch, Settings::default(), run).unwrap();
        driver.plan_jobs().map(|jobs| jobs.len())
    };
    assert_eq!(plan("in").unwrap(), 1);
    assert!(
        plan("none")
            .unwrap_err()
            .message
            .contains("Missing input files")
    );
}

#[test]
fn delivers_protected_objects() {
    let server = Server::start();
    let folder = tempfile::tempdir().unwrap();
    let workflow = format!(
        "storage:\n    provider='http'\nrule make:\n    output: protected(storage.http('{}/new'))\n    shell: 'touch {{output}}'\n",
        server.address
    );
    let launch = launch(folder.path(), &workflow);
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let tasks = driver.start().unwrap();
    let output = folder.path().join("result");
    std::fs::write(&output, b"output bytes").unwrap();
    let file = OutputFile {
        path: tasks[0].outputs[0].clone(),
        location: output.to_string_lossy().into_owned(),
        ..OutputFile::default()
    };
    let outcome = Outcome {
        id: tasks[0].id,
        files: vec![file],
        ..Outcome::default()
    };
    driver.complete(outcome).unwrap();
    let delivery = driver.deliveries().remove(0);
    assert_eq!(delivery.target, format!("{}/new", server.address));
    driver.delivered(&delivery).unwrap();
}

/// As Snakemake 9.27, a wrapper on the web runs in the `environment.yaml` of its folder, which
/// the run fetches through its storage as it fetches `wrapper.py`, and records with its digest.
#[test]
fn fetches_wrapper_environments() {
    let server = Server::start();
    let environment = b"channels: [conda-forge]\ndependencies: [fastqc=0.12.1]\n";
    {
        let mut files = server.files.lock().unwrap();
        files.insert("/wraps/demo/wrapper.py".into(), b"print('demo')\n".to_vec());
        files.insert("/wraps/demo/environment.yaml".into(), environment.to_vec());
    }
    let folder = tempfile::tempdir().unwrap();
    std::fs::create_dir(folder.path().join("envs")).unwrap();
    std::fs::write(
        folder.path().join("envs/local.yaml"),
        "dependencies: [jq]\n",
    )
    .unwrap();
    let workflow = format!(
        "rule all:\n    input: 'o', 'p'\nrule a:\n    output: 'o'\n    wrapper: '{}/wraps/demo'\nrule b:\n    output: 'p'\n    conda: 'file:envs/local.yaml'\n    shell: 'touch {{output}}'\n",
        server.address
    );
    let launch = launch(folder.path(), &workflow);
    let storage = Storage::default().public_only(&["127.0.0.1".into()]);
    let mut session = Session::new(&launch, &storage).unwrap();
    let tasks = session.start().unwrap();
    let image = |step: &str| {
        let task = tasks.iter().find(|task| task.step == step).unwrap();
        let image = task.image.clone().unwrap_or_default();
        image.strip_prefix("conda-env:").map(str::to_owned).unwrap()
    };
    let file = image("a");
    assert!(Path::new(&file).starts_with(&launch.scratch), "{file}");
    assert_eq!(std::fs::read(&file).unwrap(), environment);
    let address = format!("{}/wraps/demo/environment.yaml", server.address);
    let fetched = storage.fetched();
    let pinned = fetched.iter().find(|fetched| fetched.address == address);
    let digest = sha2::Sha256::digest(environment);
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let digest = format!("sha256:{digest}");
    assert_eq!(
        pinned.map(|pinned| pinned.digest.as_str()),
        Some(digest.as_str())
    );
    // The noted copies stay where the run reads them, for the store to keep for a repeat.
    assert_eq!(fetched.len(), 2, "{fetched:?}");
    for fetched in &fetched {
        let copy = std::fs::read(&fetched.copy).unwrap_or_default();
        let digest = sha2::Sha256::digest(&copy);
        let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(fetched.digest, format!("sha256:{digest}"), "{fetched:?}");
    }
    assert!(
        fetched
            .iter()
            .any(|fetched| fetched.copy == Path::new(&file))
    );
    // A `file:` address is a path from the folder of the Snakefile.
    let local = folder.path().join("envs/local.yaml");
    assert_eq!(image("b"), local.to_string_lossy());
}

/// A later run that finds the files of a wrapper in the shared mirror notes them as read as
/// the first run did, and a repeat reads the copy that the repeated run read in its own mirror.
#[test]
fn notes_cached_copies() {
    let server = Server::start();
    let address = format!("{}/wraps/demo/environment.yaml", server.address);
    {
        let mut files = server.files.lock().unwrap();
        files.insert("/wraps/demo/wrapper.py".into(), b"print('demo')\n".to_vec());
        files.insert(
            "/wraps/demo/environment.yaml".into(),
            b"dependencies: [jq]\n".to_vec(),
        );
    }
    let folder = tempfile::tempdir().unwrap();
    let workflow = format!(
        "rule a:\n    output: 'o'\n    wrapper: '{}/wraps/demo'\n",
        server.address
    );
    let launch = launch(folder.path(), &workflow);
    let located = |storage: &Storage| {
        let tasks = Session::new(&launch, storage).unwrap().start().unwrap();
        let image = tasks[0].image.clone().unwrap_or_default();
        let file = image.strip_prefix("conda-env:").unwrap().to_owned();
        let text = std::fs::read_to_string(&file).unwrap();
        (file, text)
    };
    let environment = |storage: &Storage| located(storage).1;
    let digest = |bytes: &[u8]| {
        let digest = sha2::Sha256::digest(bytes);
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("sha256:{hex}")
    };
    let noted = |storage: &Storage| {
        let mut fetched = storage.fetched();
        fetched.sort_by(|a, b| a.address.cmp(&b.address));
        let noted = fetched.into_iter();
        noted
            .map(|fetched| {
                (
                    fetched.address,
                    fetched.digest,
                    fetched.copy,
                    fetched.version,
                )
            })
            .collect::<Vec<_>>()
    };
    let first = Storage::default();
    assert_eq!(environment(&first), "dependencies: [jq]\n");
    assert_eq!(noted(&first).len(), 2);
    // The web has another version now; the next run reads and notes the copy in the mirror.
    let changed = b"dependencies: [yq]\n".to_vec();
    server
        .files
        .lock()
        .unwrap()
        .insert("/wraps/demo/environment.yaml".into(), changed);
    let second = Storage::default();
    assert_eq!(environment(&second), "dependencies: [jq]\n");
    assert_eq!(noted(&second), noted(&first));
    let pinned = folder.path().join("pinned.yaml");
    std::fs::write(&pinned, "dependencies: [zstd]\n").unwrap();
    let kept = first
        .fetched()
        .into_iter()
        .find(|fetched| fetched.address == address);
    let third = Storage::default();
    third.pin(storage::Fetched {
        copy: pinned,
        digest: digest(b"dependencies: [zstd]\n"),
        size: 21,
        version: Some("\"pinned\"".into()),
        ..kept.unwrap()
    });
    let (file, text) = located(&third);
    assert_eq!(text, "dependencies: [zstd]\n");
    // The pinned bytes and their version are in a mirror of that run alone; the copies that
    // other runs read and keep stay as they are.
    let version = std::fs::read_to_string(format!("{file}.version")).unwrap();
    assert_eq!(version, "\"pinned\"");
    for fetched in first.fetched() {
        assert_ne!(fetched.copy, Path::new(&file));
        let bytes = std::fs::read(&fetched.copy).unwrap();
        assert_eq!(digest(&bytes), fetched.digest, "{fetched:?}");
    }
    let fourth = Storage::default();
    assert_eq!(environment(&fourth), "dependencies: [jq]\n");
    assert_eq!(noted(&fourth), noted(&first));
}

/// A run with pins, like a repeat, reads its pinned copies elsewhere, but its tasks see the
/// paths that other runs see: of a file next to a remote include and of a script of a local
/// `gitfile`, so that their cache keys stay the same.
#[test]
fn keeps_pinned_paths() {
    use gix::objs::tree::{Entry, EntryKind};
    let server = Server::start();
    let rules = "rule b:\n    input: workflow.source_path('data.txt')\n    output: 'p'\n    shell: 'cat {input} > {output}'\n";
    {
        let mut files = server.files.lock().unwrap();
        files.insert("/wf/rules.smk".into(), rules.as_bytes().to_vec());
        files.insert("/wf/data.txt".into(), b"web\n".to_vec());
    }
    let folder = tempfile::tempdir().unwrap();
    let repository = gix::init(folder.path().join("repo")).unwrap();
    let entry = |name: &str, kind: EntryKind, oid| Entry {
        mode: kind.into(),
        filename: name.into(),
        oid,
    };
    let script = repository.write_blob("print('s')\n").unwrap().detach();
    let scripts = gix::objs::Tree {
        entries: vec![entry("s.py", EntryKind::Blob, script)],
    };
    let scripts = repository.write_object(&scripts).unwrap().detach();
    let top = gix::objs::Tree {
        entries: vec![entry("scripts", EntryKind::Tree, scripts)],
    };
    let top = repository.write_object(&top).unwrap().detach();
    let person = gix::actor::SignatureRef {
        name: "test".into(),
        email: "test@example.org".into(),
        time: "0 +0000",
    };
    let parents: Vec<gix::ObjectId> = Vec::new();
    (repository.commit_as(person, person, "refs/heads/main", "s", top, parents)).unwrap();
    let workflow = format!(
        "rule all:\n    input: 'o', 'p'\ninclude: '{}/wf/rules.smk'\nrule a:\n    output: 'o'\n    script: gitfile('repo', 'scripts/s.py', ref='main')\n",
        server.address
    );
    let launch = launch(folder.path(), &workflow);
    let run = |storage: &Storage| {
        let tasks = Session::new(&launch, storage).unwrap().start().unwrap();
        let mut seen = Vec::new();
        let mut sources = Vec::new();
        for task in tasks {
            let mut inputs = Vec::new();
            for input in task.inputs {
                sources.push((input.path.clone(), input.source));
                inputs.push((input.path, input.content));
            }
            inputs.sort();
            seen.push((task.step, task.command, inputs));
        }
        seen.sort();
        (seen, sources)
    };
    let (unpinned, sources) = run(&Storage::default());
    let data = |sources: &[(String, String)]| {
        let found = sources
            .iter()
            .find(|(path, _)| path.ends_with("/wf/data.txt"));
        found.cloned().unwrap()
    };
    let (path, shared) = data(&sources);
    let copy = folder.path().join("pinned.txt");
    std::fs::write(&copy, "pinned\n").unwrap();
    let digest = sha2::Sha256::digest(b"pinned\n");
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let pinned = Storage::default();
    pinned.pin(storage::Fetched {
        address: format!("{}/wf/data.txt", server.address),
        copy,
        digest: format!("sha256:{hex}"),
        size: 7,
        time: std::time::SystemTime::UNIX_EPOCH,
        version: None,
    });
    let (seen, sources) = run(&pinned);
    assert_eq!(seen, unpinned);
    let (pinned_path, source) = data(&sources);
    assert_eq!(pinned_path, path);
    assert_eq!(std::fs::read_to_string(source).unwrap(), "pinned\n");
    assert_eq!(std::fs::read_to_string(shared).unwrap(), "web\n");
}

/// A confined run fetches the environment file of a rule only from a host that it allows.
#[test]
fn confines_environment_hosts() {
    let server = Server::start();
    server
        .files
        .lock()
        .unwrap()
        .insert("/envs/qc.yaml".into(), b"dependencies: [jq]\n".to_vec());
    let folder = tempfile::tempdir().unwrap();
    let workflow = format!(
        "rule a:\n    output: 'o'\n    conda: '{}/envs/qc.yaml'\n    shell: 'touch {{output}}'\n",
        server.address
    );
    let launch = launch(folder.path(), &workflow);
    let confined = Storage::default().public_only(&[]);
    let mut session = Session::new(&launch, &confined).unwrap();
    let error = session.start().unwrap_err();
    assert!(
        error.message.contains("Cannot fetch the Conda environment"),
        "{error}"
    );
    assert!(confined.fetched().is_empty());
    drop(session);
    let allowed = Storage::default().public_only(&["127.0.0.1".into()]);
    let mut session = Session::new(&launch, &allowed).unwrap();
    let tasks = session.start().unwrap();
    let image = tasks[0].image.as_deref().unwrap_or_default();
    let file = image.strip_prefix("conda-env:").unwrap();
    assert_eq!(std::fs::read(file).unwrap(), b"dependencies: [jq]\n");
}

#[test]
fn transfers_s3_objects() {
    let server = Server::start();
    let folder = tempfile::tempdir().unwrap();
    let config = config_file::ConfigFile::parse(&format!("[storage.test]\ntype = 's3'\nprefixes = ['s3://bucket/']\nendpoint = '{}'\nanonymous = true\nregion = 'local'\n", server.address), &folder.path().join("uwe.toml")).unwrap();
    let storage = Storage::from_config(&config).unwrap();
    let launch = launch(
        folder.path(),
        "storage objects:\n    provider='s3'\nrule make:\n    input: storage.objects('s3://bucket/in')\n    output: storage.objects('s3://bucket/out')\n    shell: 'cat {input} > {output}'\n",
    );
    let mut session = Session::new(&launch, &storage).unwrap();
    let tasks = session.start().unwrap();
    assert_eq!(tasks.len(), 1);
    let input = storage
        .blocking()
        .fetch(&tasks[0].inputs[0].source, &folder.path().join("downloads"))
        .unwrap();
    assert_eq!(std::fs::read(&input).unwrap(), b"input bytes");
    let output = folder.path().join("result");
    std::fs::write(&output, b"output bytes").unwrap();
    session
        .complete(Outcome {
            id: tasks[0].id,
            files: vec![OutputFile {
                path: tasks[0].outputs[0].clone(),
                location: output.to_string_lossy().into_owned(),
                ..OutputFile::default()
            }],
            ..Outcome::default()
        })
        .unwrap();
    let deliveries = session.deliveries.lock().unwrap().clone();
    assert_eq!(deliveries[0].target, "s3://bucket/out");
    storage
        .blocking()
        .upload(&output, &deliveries[0].target)
        .unwrap();
    assert_eq!(server.files.lock().unwrap()["/bucket/out"], b"output bytes");
    // The run ended; another run of the folder may take its lock now.
    drop(session);
    server
        .files
        .lock()
        .unwrap()
        .insert("/bucket/in".into(), b"fresh bytes".to_vec());
    let mut changed = Session::new(&launch, &storage).unwrap();
    let changed = changed.start().unwrap();
    let fresh = storage
        .blocking()
        .fetch(
            &changed[0].inputs[0].source,
            &folder.path().join("downloads"),
        )
        .unwrap();
    assert_ne!(input, fresh);
    assert_eq!(std::fs::read(fresh).unwrap(), b"fresh bytes");
    assert_eq!(std::fs::read(input).unwrap(), b"input bytes");
}

#[test]
fn maps_default_storage() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("in"), "input").unwrap();
    let profiles = folder.path().join("profiles/default");
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(
        profiles.join("config.yaml"),
        format!(
            "default-storage-provider: fs\ndefault-storage-prefix: {}\n",
            folder.path().display()
        ),
    )
    .unwrap();
    let launch = launch(
        folder.path(),
        "rule make:\n    input: lambda wildcards: 'in'\n    output: 'out'\n    shell: 'cat {input} > {output}'\n",
    );
    let mut session = Session::new(&launch, &Storage::default()).unwrap();
    let tasks = session.start().unwrap();
    assert_eq!(
        tasks[0].inputs[0].source,
        format!("file://{}/in", folder.path().display())
    );
    assert!(tasks[0].outputs[0].starts_with(".snakemake/storage/fs/"));
    let workflow = "rule make:\n    input: storage(['in'])\n    output: local('out')\n    shell: 'cat {input} > {output}'\n";
    std::fs::write(folder.path().join("Snakefile"), workflow).unwrap();
    drop(session);
    let mut session = Session::new(&launch, &Storage::default()).unwrap();
    let tasks = session.start().unwrap();
    assert_eq!(
        tasks[0].inputs[0].source,
        format!("file://{}/in", folder.path().display())
    );
    assert_eq!(tasks[0].outputs, ["out"]);
    let override_file = profiles.join("override.yaml");
    std::fs::write(&override_file, "default-storage-prefix: ''\n").unwrap();
    let mut overridden = launch.clone();
    overridden.profiles = vec![
        profiles.join("config.yaml").to_string_lossy().into_owned(),
        override_file.to_string_lossy().into_owned(),
    ];
    drop(session);
    let mut session = Session::new(&overridden, &Storage::default()).unwrap();
    assert_eq!(
        session.start().unwrap()[0].inputs[0].path,
        ".snakemake/storage/fs/in"
    );
    for provider in ["sftp", "xrootd", "zenodo", "irods", "unknown"] {
        let launch = launch.clone();
        std::fs::write(
            folder.path().join("Snakefile"),
            format!(
                "rule make:\n    input: storage.{provider}('data')\n    output: local('out')\n"
            ),
        )
        .unwrap();
        let error = snakemake_runtime::driver_with(&launch, Settings::default())
            .unwrap()
            .start()
            .unwrap_err();
        assert!(error.unsupported, "{error}");
    }
}

#[test]
fn stages_unflagged_inputs() {
    let server = Server::start();
    let folder = tempfile::tempdir().unwrap();
    let config = config_file::ConfigFile::parse(&format!("[storage.test]\ntype = 's3'\nprefixes = ['s3://bucket/']\nendpoint = '{}'\nanonymous = true\nregion = 'local'\n", server.address), &folder.path().join("uwe.toml")).unwrap();
    let storage = Storage::from_config(&config).unwrap();
    let launch = launch(
        folder.path(),
        "rule all:\n    input: 'result'\nrule seed:\n    output: storage.s3('s3://bucket/in')\n    shell: 'false'\nrule make:\n    input: str(rules.seed.output[0])\n    output: 'result'\n    shell: 'cat {input} > {output}'\n",
    );
    let mut session = Session::new(&launch, &storage).unwrap();
    let tasks = session.start().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "make");
    assert_eq!(tasks[0].inputs[0].source, "s3://bucket/in");
}

#[test]
fn retains_storage_times() {
    let folder = tempfile::tempdir().unwrap();
    for name in ["in", "out"] {
        std::fs::write(folder.path().join(name), name).unwrap();
    }
    let launch = launch(
        folder.path(),
        "rule make:\n    input: storage.fs('in')\n    output: storage.fs('out')\n    shell: 'cat {input} > {output}'\n",
    );
    for (input, output, count) in [(200, 100, 1), (200, 300, 0)] {
        for (name, nanos) in [("in", input), ("out", output)] {
            let time = std::time::UNIX_EPOCH + std::time::Duration::new(100, nanos);
            std::fs::File::open(folder.path().join(name))
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(time))
                .unwrap();
        }
        let mut session = Session::new(&launch, &Storage::default()).unwrap();
        assert_eq!(session.start().unwrap().len(), count);
    }
}

/// Snakemake's test_storage registers S3 with `retries=5`, a setting that changes no file;
/// settings with credentials or addresses stay with the storage settings of uwe, which
/// the refusal names.
#[test]
fn accepts_pacing_settings() {
    let folder = tempfile::tempdir().unwrap();
    for (setting, accepted) in [
        ("retries=5, keep_local=True", true),
        ("endpoint_url='x'", false),
        ("access_key='x'", false),
    ] {
        let workflow = format!(
            "storage:\n    provider='s3', {setting}\nrule make:\n    output: 'out'\n    shell: 'touch {{output}}'\n"
        );
        let launch = launch(folder.path(), &workflow);
        let mut session = Session::new(&launch, &Storage::default()).unwrap();
        match session.start() {
            Ok(tasks) => assert!(accepted && tasks.len() == 1, "{setting}"),
            Err(error) => {
                assert!(!accepted && error.unsupported, "{setting}: {error}");
                // It names the setting of the uwe config file that replaces it.
                let key = setting.split('=').next().unwrap();
                let replaced = if key == "endpoint_url" {
                    "`endpoint`"
                } else {
                    "`access_key_id`"
                };
                assert!(error.message.contains(replaced), "{error}");
                assert!(error.message.contains("type = \"s3\""), "{error}");
            }
        }
    }
}

/// A temporary output in outside storage that was asked for earlier is remade when asked for
/// again after a later run remade it with new parameters without uploading it.
#[test]
fn remakes_remote_temporary() {
    let server = Server::start();
    let folder = tempfile::tempdir().unwrap();
    let raw = folder.path().join("raw.txt");
    std::fs::write(&raw, "raw").unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(50);
    std::fs::File::options()
        .write(true)
        .open(&raw)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let remote = format!("{}/tmp", server.address);
    let first = format!(
        "storage:\n    provider='http'\nrule finish:\n    input: storage.http('{remote}')\n    output: 'final.txt'\n    shell: 'unused'\nrule prep:\n    input: 'raw.txt'\n    output: temp(storage.http('{remote}'))\n    params: version=1\n    shell: 'unused'\n"
    );
    let run = |targets: &[&str], workflow: &str, text: &[u8]| {
        let mut launch = launch(folder.path(), workflow);
        launch.targets = targets.iter().map(|name| (*name).into()).collect();
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let mut steps = Vec::new();
        let mut tasks = driver.start().unwrap();
        while let Some(task) = tasks.pop() {
            let made = folder.path().join(format!("made-{}", task.step));
            std::fs::write(&made, text).unwrap();
            let outcome = Outcome {
                id: task.id,
                files: vec![OutputFile {
                    path: task.outputs[0].clone(),
                    location: made.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                }],
                ..Outcome::default()
            };
            tasks.extend(driver.complete(outcome).unwrap());
            for delivery in driver.deliveries() {
                if delivery.target == remote {
                    let bytes = std::fs::read(&delivery.location).unwrap();
                    server.files.lock().unwrap().insert("/tmp".into(), bytes);
                } else {
                    workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
                }
                driver.delivered(&delivery).unwrap();
            }
            steps.push(task.step);
        }
        driver.finish().unwrap();
        steps
    };
    assert_eq!(run(&["prep"], &first, b"v1"), ["prep"]);
    assert_eq!(server.files.lock().unwrap().get("/tmp").unwrap(), b"v1");
    let second = first.replace("version=1", "version=2");
    assert_eq!(run(&["finish"], &second, b"v2"), ["prep", "finish"]);
    assert_eq!(server.files.lock().unwrap().get("/tmp").unwrap(), b"v1");
    assert!(run(&["finish"], &second, b"v2").is_empty());
    assert_eq!(run(&["prep"], &second, b"v2"), ["prep"]);
    assert_eq!(server.files.lock().unwrap().get("/tmp").unwrap(), b"v2");
    assert!(run(&["prep"], &second, b"v2").is_empty());
}

/// In a shared directory a result whose upload failed is made again, as the storage still holds
/// the old one.
#[test]
fn repeats_failed_uploads() {
    let server = Server::start();
    let folder = tempfile::tempdir().unwrap();
    let remote = format!("{}/out", server.address);
    let workflow = format!(
        "storage:\n    provider='http'\nrule make:\n    output: storage.http('{remote}')\n    params: version=2\n    shell: 'unused'\n"
    );
    let mut launch = launch(folder.path(), &workflow);
    launch.forceall = true;
    let start = |launch: &Launch| {
        let options = snakemake_runtime::RunSettings {
            shared_workdir: true,
            ..Default::default()
        };
        snakemake_runtime::driver_with_options(launch, Default::default(), options).unwrap()
    };
    let mut driver = start(&launch);
    let task = driver.start().unwrap().remove(0);
    let made = folder.path().join("made");
    std::fs::write(&made, "new output").unwrap();
    // The job writes in place, and the file stays there when the upload fails.
    let placed = folder.path().join(&task.outputs[0]);
    std::fs::create_dir_all(placed.parent().unwrap()).unwrap();
    std::fs::write(&placed, "new output").unwrap();
    let outcome = Outcome {
        id: task.id,
        files: vec![OutputFile {
            path: task.outputs[0].clone(),
            location: made.to_string_lossy().into_owned(),
            ..OutputFile::default()
        }],
        ..Outcome::default()
    };
    driver.complete(outcome.clone()).unwrap();
    let uploads = driver.deliveries();
    assert!(uploads.iter().any(|upload| upload.target == remote));
    drop(driver);

    launch.forceall = false;
    let mut driver = start(&launch);
    let tasks = driver.start().unwrap();
    assert_eq!(tasks.len(), 1, "the failed upload is repeated");
    let id = tasks[0].id;
    driver.complete(Outcome { id, ..outcome }).unwrap();
    for upload in driver.deliveries() {
        driver.delivered(&upload).unwrap();
    }
    driver.finish().unwrap();
    drop(driver);
    assert!(start(&launch).start().unwrap().is_empty());
}
