//! Checks the Nomad backend against a local fake of the Nomad HTTP API that runs each job's
//! command here, and its job bodies against the requests of the real nf-nomad.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use executor::batch::Helper;
use executor::remote::RemoteStage;
use executor::{Backend, ExecutorError, Job, Staged, Staging};
use nomad_executor::{Cleanup, Client, NomadBackend, Settings};
use serde_json::{Value, json};
use task_model::{Accelerator, FORMAT, Image, OutputRule, Placement, TaskSpec};
use tokio_util::sync::CancellationToken;

use common::FakeNomad;

/// An image with a digest, which needs no registry.
const IMAGE: &str =
    "ubuntu@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The test program as the helper of the jobs: it runs `stage_helper` with the arguments.
fn helper(folder: &Path) -> std::path::PathBuf {
    let program = std::env::current_exe().expect("this program");
    let script = format!(
        "#!/bin/sh\nIFS=$(printf '\\037')\nUWE_TEST_STAGE=\"$*\" exec '{}' --exact \
         stage_helper --nocapture --test-threads=1\n",
        program.to_string_lossy().replace('\'', r"'\''")
    );
    let path = folder.join("helper");
    std::fs::create_dir_all(folder).expect("makes the folder");
    std::fs::write(&path, script).expect("writes the helper");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&path, mode).expect("runs");
    path
}

#[test]
fn stage_helper() {
    if let Ok(arguments) = std::env::var("UWE_TEST_STAGE") {
        let arguments: Vec<String> = arguments.split('\u{1f}').map(str::to_owned).collect();
        // The first argument is `__stage`, as the uwe program takes it.
        executor::helper::main(&arguments[1..]).expect("the helper stages");
    }
}

/// Settings like those of the fixture: one datacenter, the namespace `lab`, no cleanup.
fn settings(fake: &FakeNomad) -> Settings {
    Settings {
        address: Some(fake.address.clone()),
        namespace: Some("lab".into()),
        datacenters: vec!["dc1".into()],
        network_mode: Some("bridge".into()),
        cleanup: Cleanup::Never,
        poll: Duration::from_millis(50),
        ..Settings::default()
    }
}

/// A backend whose calls go to the fake; with `stage`, through a staging root in `folder`.
fn backend(folder: &Path, settings: Settings, stage: bool) -> NomadBackend {
    let address = settings.address.clone().unwrap_or_default();
    let mut client = Client::new(
        &address,
        Some("not-a-real-token".into()),
        Some("lab".into()),
        None,
    );
    client.pause = Duration::from_millis(10);
    let stage = stage.then(|| RemoteStage {
        objects: content_store::Store::local(&folder.join("staging")).expect("a store"),
        expiry: Duration::from_secs(600),
        max_outputs: 4,
        credentials: false,
        cleanup: true,
        multipart: None,
    });
    let scratch = folder.join("scratch");
    let mut backend = NomadBackend::new(client, settings, scratch, stage, None).expect("a backend");
    backend.staging_time = Duration::ZERO;
    backend.configs = executor::registry::ImageConfigs::known([(
        IMAGE.into(),
        executor::registry::ImageConfig::default(),
    )]);
    backend
}

fn spec(script: &str) -> TaskSpec {
    TaskSpec {
        output_manifest: None,
        run_as: None,
        format: FORMAT,
        namespace: String::new(),
        image: Some(Image {
            reference: IMAGE.into(),
            platform: None,
        }),
        arguments: vec!["/bin/sh".into(), "-c".into(), script.into()],
        workdir: None,
        environment: BTreeMap::new(),
        inputs: Vec::new(),
        outputs: vec![OutputRule {
            pattern: "out.txt".into(),
        }],
        stdin: None,
        containers: Vec::new(),
        replaces_entrypoint: false,
        success_codes: Default::default(),
    }
}

/// The resources and `nomadOptions` of the `ALIGN` process of the fixture.
fn align() -> Placement {
    let options = json!({
        "nodePool": "highmem",
        "meta": {"owner": "team-x"},
        "priority": "high",
        "failures": {"reschedule": {"attempts": 2, "delay": "10s"}},
    });
    Placement {
        cpus: 2,
        memory_bytes: Some(3 << 30),
        time_seconds: Some(3600),
        accelerators: vec![Accelerator {
            count: 1,
            kind: None,
        }],
        options: [("nomadOptions".to_owned(), options)].into(),
        ..Placement::default()
    }
}

/// The body of a recorded job registration of the fixture, by its process.
fn recorded(process: &str) -> Value {
    let text = include_str!("fixtures/nf_nomad_requests.jsonl");
    let request = (text.lines())
        .map(|line| serde_json::from_str::<Value>(line).expect("a JSON line"))
        .find(|request| {
            request["method"] == "POST"
                && request["body"]["Job"]["Meta"]["nf_process_name"] == process
        })
        .expect("a recorded registration");
    assert_eq!(request["path"], "/v1/jobs?namespace=lab");
    request["body"]["Job"].clone()
}

async fn run(
    backend: &NomadBackend,
    name: &str,
    spec: &TaskSpec,
    placement: &Placement,
    staging: &Staging,
) -> Result<executor::Finished, ExecutorError> {
    let job = Job {
        name,
        spec,
        staging,
        placement,
    };
    backend.run(job, &CancellationToken::new()).await
}

/// Two tasks of shared folders run as the fixture's `ALIGN` and `SMALL`: their jobs have the
/// fields that nf-nomad sends, but no privileges, and Nomad's durations in nanoseconds.
#[tokio::test]
async fn matches_recorded_jobs() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let backend = backend(folder.path(), settings(&fake), false);
    let source = folder.path().join("in.txt");
    std::fs::write(&source, "hello\n").expect("writes the input");
    let staging = Staging {
        inputs: vec![Staged {
            path: "in.txt".into(),
            source,
            ..Staged::default()
        }],
        ..Staging::default()
    };
    let spec = spec("tr a-z A-Z < in.txt > out.txt");
    let finished = run(&backend, "run-ALIGN-1-1", &spec, &align(), &staging)
        .await
        .expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let output = std::fs::read_to_string(finished.local_path("out.txt")).expect("the output");
    assert_eq!(output, "HELLO\n");
    let small = Placement::default();
    let empty = Staging::default();
    let finished = run(&backend, "run-SMALL-2-1", &spec_small(), &small, &empty).await;
    assert_eq!(finished.expect("the job ends").exit_code, Some(0));
    let registered = fake.requests("POST /v1/jobs");
    assert_eq!(registered.len(), 2);
    assert!(
        registered
            .iter()
            .all(|request| request.path == "/v1/jobs?namespace=lab")
    );
    assert!(
        registered
            .iter()
            .all(|request| request.token == "not-a-real-token")
    );
    for (request, process) in registered.iter().zip(["ALIGN", "SMALL"]) {
        let ours = &request.json()["Job"];
        let theirs = recorded(process);
        for key in ["Type", "Datacenters", "Namespace", "NodePool", "Priority"] {
            assert_eq!(ours[key], theirs[key], "{process} {key}");
        }
        let (group, recorded_group) = (&ours["TaskGroups"][0], &theirs["TaskGroups"][0]);
        assert_eq!(
            group["RestartPolicy"]["Attempts"],
            recorded_group["RestartPolicy"]["Attempts"]
        );
        let reschedule = &group["ReschedulePolicy"];
        assert_eq!(
            reschedule["Attempts"],
            recorded_group["ReschedulePolicy"]["Attempts"]
        );
        let (task, recorded_task) = (&group["Tasks"][0], &recorded_group["Tasks"][0]);
        assert_eq!(task["Driver"], recorded_task["Driver"]);
        assert_eq!(task["Resources"], recorded_task["Resources"], "{process}");
        assert_eq!(
            task["Config"]["network_mode"],
            recorded_task["Config"]["network_mode"]
        );
        // nf-nomad starts privileged containers; uwe never does.
        assert_eq!(recorded_task["Config"]["privileged"], true);
        assert_eq!(task["Config"]["privileged"], false);
        assert_eq!(task["Config"]["image"], IMAGE);
        let owner = &theirs["Meta"]["owner"];
        assert_eq!(&ours["Meta"]["owner"], owner, "{process}");
    }
    // nf-nomad sends the delay of `10s` as 10000, which Nomad reads as nanoseconds.
    let align = &registered[0].json()["Job"]["TaskGroups"][0]["ReschedulePolicy"];
    assert_eq!(
        recorded("ALIGN")["TaskGroups"][0]["ReschedulePolicy"]["Delay"],
        10_000
    );
    assert_eq!(align["Delay"], 10_000_000_000u64);
    let task = &registered[0].json()["Job"]["TaskGroups"][0]["Tasks"][0];
    let user = task["User"].as_str().expect("a user");
    assert!(user.contains(':') && !user.starts_with("0:"), "{user}");
    assert!(!fake.requests("GET /v1/job/").is_empty());
    assert!(
        fake.requests("DELETE").is_empty(),
        "cleanup never keeps the jobs"
    );
}

/// A task of a shared folder also gives the outputs that its JSON output manifest names.
#[tokio::test]
async fn reads_output_manifests() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let backend = backend(folder.path(), settings(&fake), false);
    let manifest = r#"{"extra": {"class": "File", "path": "extra.txt"}}"#;
    let mut spec = spec(&format!(
        "echo out > out.txt; echo extra > extra.txt; echo '{manifest}' > cwl.output.json"
    ));
    spec.output_manifest = Some("cwl.output.json".into());
    let (placement, staging) = (Placement::default(), Staging::default());
    let finished = run(&backend, "run-JSON-1-1", &spec, &placement, &staging)
        .await
        .expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let paths: Vec<&str> = (finished.files.iter())
        .map(|file| file.path.as_str())
        .collect();
    assert!(paths.contains(&"extra.txt"), "{paths:?}");
}

fn spec_small() -> TaskSpec {
    let mut small = spec("true");
    small.outputs.clear();
    small
}

/// A task of a staging root gets the helper by an artifact with its SHA-256, which the job
/// command places, and its inputs and outputs through the staging root.
#[tokio::test]
async fn runs_staged_jobs() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let helper = helper(folder.path());
    let bytes = std::fs::read(&helper).expect("reads the helper");
    let sha256 = task_model::Digest::sha256(&bytes).hex().to_owned();
    let settings = Settings {
        task_folder: folder.path().join("node").to_string_lossy().into_owned(),
        helper: Some(Helper::Download {
            url: format!("file://{}", helper.display()),
            sha256: sha256.clone(),
        }),
        cleanup: Cleanup::Always,
        ..settings(&fake)
    };
    let backend = backend(folder.path(), settings, true);
    let source = folder.path().join("in.txt");
    std::fs::write(&source, "hello\n").expect("writes the input");
    let given = folder.path().join("given/in.txt");
    let staging = Staging {
        inputs: ["in.txt".as_ref(), given.as_path()]
            .map(|path| Staged {
                path: path.to_string_lossy().into_owned(),
                source: source.clone(),
                ..Staged::default()
            })
            .into(),
        ..Staging::default()
    };
    let script = format!("cat in.txt '{}' | tr a-z A-Z > out.txt", given.display());
    let mut spec = spec(&script);
    spec.workdir = Some(folder.path().join("place").to_string_lossy().into_owned());
    let finished = run(
        &backend,
        "run-UPPER-1-1",
        &spec,
        &Placement::default(),
        &staging,
    )
    .await
    .expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let output = std::fs::read_to_string(finished.local_path("out.txt")).expect("the output");
    assert_eq!(output, "HELLO\nHELLO\n");
    let body = fake.requests("POST /v1/jobs")[0].json();
    let task = &body["Job"]["TaskGroups"][0]["Tasks"][0];
    let artifact = &task["Artifacts"][0];
    assert_eq!(
        artifact["GetterOptions"]["checksum"],
        format!("sha256:{sha256}")
    );
    assert_eq!(artifact["RelativeDest"], "local/uwe");
    assert!(task.get("User").is_none(), "{task}");
    let id = &fake.jobs()[0];
    assert!(fake.purged(id), "cleanup always purges the job");
}

/// A task that runs as Kubernetes runs it takes the user of its image, and no other one.
#[tokio::test]
async fn keeps_image_users() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let settings = Settings {
        task_folder: folder.path().join("node").to_string_lossy().into_owned(),
        helper: Some(Helper::Path(
            helper(folder.path()).to_string_lossy().into_owned(),
        )),
        ..settings(&fake)
    };
    let backend = backend(folder.path(), settings, true);
    let mut spec = spec("echo hello > out.txt");
    (spec.replaces_entrypoint, spec.workdir) = (true, Some("/tmp".into()));
    spec.outputs[0].pattern = format!("{}/out.txt", folder.path().display());
    spec.arguments[2] = format!("pwd > '{}'", spec.outputs[0].pattern);
    spec.run_as = Some(task_model::RunAs::default());
    let empty = Staging::default();
    let finished = run(
        &backend,
        "run-IMAGE-1-1",
        &spec,
        &Placement::default(),
        &empty,
    )
    .await
    .expect("ends");
    let output = std::fs::read_to_string(finished.local_path(&spec.outputs[0].pattern));
    assert_eq!(
        output.expect("the output"),
        "/tmp\n",
        "it starts in its folder"
    );
    spec.run_as = Some(task_model::RunAs {
        user: Some(5),
        group: None,
    });
    let refused = run(
        &backend,
        "run-IMAGE-2-1",
        &spec,
        &Placement::default(),
        &empty,
    )
    .await;
    assert!(
        matches!(refused, Err(ExecutorError::Unsupported(_))),
        "{refused:?}"
    );
}

/// A volume of the settings outlives a job, so a task whose files would stay there is refused
/// before it starts; one that only works there runs.
#[tokio::test]
async fn spares_shared_volumes() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let shared = folder.path().join("shared");
    std::fs::create_dir(&shared).expect("makes the folder");
    let place = shared.to_string_lossy().into_owned();
    let volume = nomad_executor::Volume {
        kind: "host".into(),
        name: "shared".into(),
        path: place.clone(),
        read_only: false,
    };
    let settings = Settings {
        task_folder: folder.path().join("node").to_string_lossy().into_owned(),
        helper: Some(Helper::Path(
            helper(folder.path()).to_string_lossy().into_owned(),
        )),
        volumes: vec![volume],
        ..settings(&fake)
    };
    let backend = backend(folder.path(), settings, true);
    let source = folder.path().join("in.txt");
    std::fs::write(&source, "hello\n").expect("writes the input");
    let made = folder
        .path()
        .join("made.txt")
        .to_string_lossy()
        .into_owned();
    for (name, path, runs) in [
        ("run-A-1-1", Some("in.txt".to_owned()), false),
        ("run-B-1-1", Some(format!("{place}/deep/in.txt")), false),
        ("run-C-1-1", None, true),
    ] {
        let mut spec = spec(&format!("pwd > '{made}'"));
        spec.outputs[0].pattern = made.clone();
        spec.workdir = Some(place.clone());
        let staging = Staging {
            inputs: path
                .map(|path| Staged {
                    path,
                    source: source.clone(),
                    ..Staged::default()
                })
                .into_iter()
                .collect(),
            ..Staging::default()
        };
        let ended = run(&backend, name, &spec, &Placement::default(), &staging).await;
        let left = std::fs::read_dir(&shared).expect("lists").count();
        assert_eq!((ended.is_ok(), left), (runs, 0), "{name}: {ended:?}");
        if let Err(error) = ended {
            assert!(
                error.to_string().contains("a volume of the settings"),
                "{error}"
            );
        }
    }
}

/// A cancelled task stops its job, which ends its command.
#[tokio::test]
async fn cancels_running_jobs() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let backend = backend(folder.path(), settings(&fake), false);
    let spec = spec("sleep 60");
    let placement = Placement::default();
    let staging = Staging::default();
    let job = Job {
        name: "run-SLOW-1-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let cancel = CancellationToken::new();
    let stop = async {
        for _ in 0..3000 {
            if fake.jobs().first().is_some_and(|id| fake.running(id)) {
                cancel.cancel();
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the job never ran");
    };
    let (ended, ()) = tokio::join!(backend.run(job, &cancel), stop);
    assert!(matches!(ended, Err(ExecutorError::Cancelled)), "{ended:?}");
    let id = fake.jobs()[0].clone();
    let stopped = fake.requests("DELETE ");
    assert_eq!(stopped.len(), 1);
    assert!(
        stopped[0].path.starts_with(&format!("/v1/job/{id}?")),
        "{}",
        stopped[0].path
    );
    // The fake notes the end of the killed command when its thread has waited for it.
    for _ in 0..3000 {
        if !fake.running(&id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!fake.running(&id));
}

/// A job that no node fits fails at once with `fail_unplaced`, with the reason of Nomad.
#[tokio::test]
async fn fails_unplaceable_jobs() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let settings = Settings {
        fail_unplaced: true,
        ..settings(&fake)
    };
    let backend = backend(folder.path(), settings, false);
    fake.unplaceable();
    let (placement, staging) = (Placement::default(), Staging::default());
    let unplaced = run(
        &backend,
        "run-NOWHERE-1-1",
        &spec_small(),
        &placement,
        &staging,
    )
    .await;
    let Err(ExecutorError::Unsupported(message)) = unplaced else {
        panic!("a placement failure: {unplaced:?}");
    };
    assert!(message.contains("no suitable nodes"), "{message}");
    assert!(message.contains("2 of 2 nodes"), "{message}");
    assert_eq!(
        fake.requests("GET /v1/job/uwe-run-nowhere-1-1/evaluations")
            .len(),
        1
    );
    let id = &fake.jobs()[0];
    assert!(fake.purged(id), "a job that cannot run is purged");
}

/// A job that waits for a node is stopped when its evaluations cannot be read, before uwe
/// ends the attempt.
#[tokio::test]
async fn stops_unread_jobs() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let backend = backend(folder.path(), settings(&fake), false);
    fake.unplaceable();
    fake.refuse_evaluations();
    let (placement, staging) = (Placement::default(), Staging::default());
    let ended = run(
        &backend,
        "run-WAIT-1-1",
        &spec_small(),
        &placement,
        &staging,
    )
    .await;
    assert!(ended.is_err(), "{ended:?}");
    let stopped = fake.requests("DELETE /v1/job/uwe-run-wait-1-1");
    assert_eq!(
        stopped.len(),
        1,
        "the job may not start after the attempt ended"
    );
}

/// A job whose allocation failed is stopped, so that Nomad does not place it again after the
/// attempt ended. The task kills its own job, as Nomad would for lack of memory.
#[tokio::test]
async fn stops_failed_jobs() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeNomad::start(&folder.path().join("fake"));
    let backend = backend(folder.path(), settings(&fake), false);
    let (placement, staging) = (Placement::default(), Staging::default());
    let killed = spec("kill -KILL 0");
    let failed = run(&backend, "run-FAIL-1-1", &killed, &placement, &staging).await;
    assert!(failed.is_err(), "{failed:?}");
    let stopped = fake.requests("DELETE /v1/job/uwe-run-fail-1-1");
    assert_eq!(stopped.len(), 1, "Nomad may not reschedule the job");
    assert!(
        !stopped[0].path.contains("purge=true"),
        "cleanup never keeps the job"
    );
}
