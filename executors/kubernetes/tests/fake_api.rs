//! Checks the Kubernetes backend with a local API server that executes job commands.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use executor::binary::{Binary, Machine};
use executor::registry::{ImageConfig, ImageConfigs};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use executor::remote::RemoteStage;
use executor::{Backend, ExecutorError, Job, Staged, Staging};
use kubernetes_executor::{
    Cluster, Helper, Isolation, JOB, Kubedal, KubernetesBackend, LABEL, Look, Peer, PodStaging,
    Pods, SharedVolume, Via, job_name,
};
use serde_json::{Value, json};
use task_model::{
    ContainerSpec, EnvironmentValue, FORMAT, Image, OutputRule, Placement, RunAs, TaskSpec,
};
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "uwe-test-token";
const NAMESPACE: &str = "uwe-test";
const JOBS: &str = "/apis/batch/v1/namespaces/uwe-test/jobs";
const PODS: &str = "/api/v1/namespaces/uwe-test/pods";
const EVENTS: &str = "/api/v1/namespaces/uwe-test/events";
const POLICIES: &str = "/apis/networking.k8s.io/v1/namespaces/uwe-test/networkpolicies";

/// A Job that the fake server runs.
struct Running {
    label: String,
    process: u32,
    deleted: bool,
    /// How many containers its pod has.
    containers: usize,
    /// The names of its init containers.
    init: Vec<String>,
}

/// What the fake server knows: its folder, the Jobs, and each request as `METHOD path`.
struct State {
    folder: PathBuf,
    jobs: BTreeMap<String, Running>,
    calls: Vec<String>,
    submitted: Vec<Value>,
    /// The NetworkPolicies that exist, by their names.
    policies: BTreeMap<String, Value>,
}

fn request(stream: &mut TcpStream) -> Option<(String, String, Option<String>, String)> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let (mut length, mut authorization) = (0, None);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        if line.trim().is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().unwrap_or(0),
            "authorization" => authorization = Some(value.trim().to_owned()),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let mut words = first.split_whitespace();
    let method = words.next()?.to_owned();
    let target = words.next()?.to_owned();
    Some((
        method,
        target,
        authorization,
        String::from_utf8_lossy(&body).into_owned(),
    ))
}

fn reply(stream: &mut TcpStream, status: &str, kind: &str, body: &str) {
    let text = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(text.as_bytes());
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Runs the init containers of a Job in turn, then its containers at once, as a process group
/// in which each container writes its exit code. The helper is the file `helper` of the folder,
/// and an `emptyDir` folder of the attempt goes away before the exit codes show.
fn start(folder: &Path, job: &Value) -> Running {
    let name = job["metadata"]["name"].as_str().unwrap_or_default();
    let pod = &job["spec"]["template"]["spec"];
    let containers = (pod["containers"].as_array()).expect("containers");
    let helper = folder.join("helper");
    let words = |container: &Value| -> Vec<String> {
        let command = container["command"].as_array().expect("a command");
        // The copy of the helper that an init container makes is the helper itself here.
        if command.get(2).is_some_and(|word| word == "install") {
            return vec!["true".into()];
        }
        let mut words = Vec::new();
        // The keys of a Secret are in the JSON file `secret-<name>` of the folder.
        for source in container["envFrom"].as_array().into_iter().flatten() {
            let name = source["secretRef"]["name"].as_str().expect("a Secret");
            let keys = std::fs::read(folder.join(format!("secret-{name}"))).expect("the Secret");
            let keys: BTreeMap<String, String> = serde_json::from_slice(&keys).expect("keys");
            words.push("env".into());
            words.extend(
                keys.iter()
                    .map(|(key, value)| quote(&format!("{key}={value}"))),
            );
        }
        words.extend(
            command
                .iter()
                .map(|word| match word.as_str().unwrap_or_default() {
                    "/uwe" | "/uwe-helper/uwe" => quote(&helper.to_string_lossy()),
                    // This machine may have no `wget`, which the pod downloads the helper with.
                    word if word.starts_with("wget ") => {
                        quote(&word.replacen("wget -q -O", "curl -fsSL -o", 1))
                    }
                    word => quote(word),
                }),
        );
        words
    };
    let volume = (pod["volumes"].as_array().into_iter().flatten())
        .find(|volume| volume["name"] == "folders" && volume.get("hostPath").is_none())
        .filter(|volume| volume["emptyDir"].is_object() || volume["csi"].is_object());
    let node = volume.map(|_| {
        let mounts = containers[0]["volumeMounts"].as_array().expect("mounts");
        let mount = mounts.iter().find(|mount| mount.get("subPath").is_none());
        mount.expect("the folder")["mountPath"]
            .as_str()
            .expect("a path")
            .to_owned()
    });
    let suffix = if node.is_some() { ".partial" } else { "" };
    let mut script = String::new();
    // A kubedal volume gets the files of its list before the pod starts, and kubedal uploads its
    // folder `upload` after the pod; its DataNode is the folder in the file `data-node`.
    let kubedal = (volume.and_then(|volume| volume["csi"]["volumeAttributes"].as_object())).map(
        |attributes| {
            let data = std::fs::read_to_string(folder.join("data-node")).expect("a DataNode");
            let data = PathBuf::from(data);
            let manifest = attributes["manifest"].as_str().expect("a file list");
            let list: Value =
                serde_json::from_slice(&std::fs::read(data.join(manifest)).expect("the list"))
                    .expect("a list");
            let node = PathBuf::from(node.as_deref().expect("the folder"));
            for directory in list["directories"].as_array().expect("directories") {
                std::fs::create_dir_all(node.join(directory.as_str().expect("a path")))
                    .expect("makes the folder");
            }
            // Version 2 places sources from where they lie, here `file://` addresses.
            let sources = list["sources"].as_array().into_iter().flatten();
            for source in sources {
                let target = node.join(source["path"].as_str().expect("a path"));
                std::fs::create_dir_all(target.parent().expect("a folder")).expect("a folder");
                let uri = source["source_uri"].as_str().expect("a source");
                std::fs::copy(uri.trim_start_matches("file://"), &target).expect("places it");
            }
            for file in list["files"].as_array().expect("files") {
                let target = node.join(file["path"].as_str().expect("a path"));
                std::fs::create_dir_all(target.parent().expect("a folder")).expect("a folder");
                let source = data.join(file["source"].as_str().expect("a source"));
                std::fs::copy(source, &target).expect("places the file");
                let mode = if file["executable"] == true {
                    0o755
                } else {
                    0o644
                };
                let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
                std::fs::set_permissions(&target, mode).expect("sets the mode");
            }
            let prefix = data.join(list["upload"]["prefix"].as_str().expect("a prefix"));
            (prefix, list.get("promote").is_some())
        },
    );
    let init: Vec<&Value> = pod["initContainers"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    for (index, container) in init.iter().enumerate() {
        let exit = folder.join(format!("{name}.init.{index}"));
        script.push_str(&format!(
            "{} || {{ echo $? > {}; exit; }}\n",
            words(container).join(" "),
            quote(&exit.to_string_lossy())
        ));
    }
    for (index, container) in containers.iter().enumerate() {
        let words = words(container);
        // An image without Bash cannot run the wrapper.
        let command = match container["image"].as_str() {
            Some("without-shell") => "(echo 'exec: \"sh\": not found' >&2; exit 127)".to_owned(),
            _ => words.join(" "),
        };
        let directory = container["workingDir"].as_str().unwrap_or("/");
        let exit = folder.join(format!("{name}.exit.{index}{suffix}"));
        script.push_str(&format!(
            "(cd {} && {command}; echo $? > {}) &\n",
            quote(directory),
            quote(&exit.to_string_lossy())
        ));
    }
    script.push_str("wait\n");
    if let (Some((prefix, promote)), Some(node)) = (&kubedal, &node) {
        let (prefix, node) = (quote(&prefix.to_string_lossy()), quote(node));
        script.push_str(&format!(
            "mkdir -p {prefix}\ncp -R {node}/upload/. {prefix}/\n"
        ));
        // Promotion gives a receipt for the first output, `out.txt` in the tests.
        if *promote {
            script.push_str(&format!(
                "digest=$(sha256sum {prefix}/files/1 | cut -d' ' -f1)\n\
                 size=$(stat -c %s {prefix}/files/1)\n\
                 printf '[{{\"path\":\"out.txt\",\"digest\":\"sha256:%s\",\"size\":%s,\
                 \"location\":\"aruna://promoted/out.txt\"}}]' \"$digest\" \"$size\" \
                 > {prefix}/control/receipts\n"
            ));
        }
    }
    if let Some(node) = node {
        let node = quote(&node);
        script.push_str(&format!(
            "rm -rf {node}/work {node}/control {node}/home {node}/outbox {node}/transfer \
             {node}/plan.json {node}/upload\n"
        ));
        let exit = quote(&folder.join(format!("{name}.exit.0")).to_string_lossy());
        script.push_str(&format!("mv {exit}{suffix} {exit}\n"));
    }
    let log = std::fs::File::create(folder.join(format!("{name}.log"))).expect("a log");
    let mut child = std::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .stdout(log.try_clone().expect("the log"))
        .stderr(log)
        .process_group(0)
        .spawn()
        .expect("runs the Job");
    let process = child.id();
    // The process is reaped when it ends, as the kubelet would.
    std::thread::spawn(move || child.wait());
    Running {
        label: job["metadata"]["labels"][LABEL]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        process,
        deleted: false,
        containers: containers.len(),
        init: (init.iter())
            .map(|container| container["name"].as_str().unwrap_or_default().to_owned())
            .collect(),
    }
}

/// The pod of a Job, as the API lists it.
fn pod(folder: &Path, name: &str, running: &Running) -> Value {
    let states: Vec<Value> = (0..running.containers)
        .map(|index| {
            let exit = std::fs::read_to_string(folder.join(format!("{name}.exit.{index}"))).ok();
            match exit.and_then(|text| text.trim().parse::<i32>().ok()) {
                Some(code) => {
                    let reason = if code == 0 { "Completed" } else { "Error" };
                    json!({"terminated": {"exitCode": code, "reason": reason}})
                }
                None => json!({"running": {}}),
            }
        })
        .collect();
    // An init container that failed keeps the containers from starting.
    let init: Vec<Value> = (running.init.iter().enumerate())
        .filter_map(|(index, container)| {
            let exit = std::fs::read_to_string(folder.join(format!("{name}.init.{index}")));
            let code = exit.ok()?.trim().parse::<i32>().ok()?;
            let ended = json!({"terminated": {"exitCode": code, "reason": "Error"}});
            Some(json!({"name": container, "state": ended}))
        })
        .collect();
    let states = match init.is_empty() {
        true => states,
        false => vec![json!({"waiting": {"reason": "PodInitializing"}}); states.len()],
    };
    // A file `unschedulable` keeps every pod waiting for a node.
    if folder.join("unschedulable").exists() {
        let condition = json!({"type": "PodScheduled", "status": "False", "reason": "Unschedulable",
            "message": "0/3 nodes are available: 3 Insufficient memory."});
        return json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": format!("{name}-pod"), "namespace": NAMESPACE,
                "labels": {"job-name": name, LABEL: running.label}},
            "status": {"phase": "Pending", "conditions": [condition]},
        });
    }
    let running_now = states.iter().any(|state| state.get("running").is_some());
    let phase = match (init.is_empty(), running_now) {
        (false, _) => "Failed",
        (true, true) => "Running",
        (true, false) => "Succeeded",
    };
    let statuses: Vec<Value> = (states.into_iter().enumerate())
        .map(|(index, state)| {
            json!({
                "name": format!("task-{index}"), "image": "image", "imageID": "", "ready": false,
                "restartCount": 0, "state": state,
            })
        })
        .collect();
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": format!("{name}-pod"),
            "namespace": NAMESPACE,
            "labels": {"job-name": name, LABEL: running.label},
        },
        "status": {
            "phase": phase,
            "podIP": "10.0.0.7",
            "conditions": [{"type": "Ready", "status": if running_now { "True" } else { "False" }}],
            "initContainerStatuses": init,
            "containerStatuses": statuses,
        },
    })
}

/// Makes the files below `folder` unreadable.
fn unreadable(folder: &Path) {
    set_modes(folder, 0o000);
}

fn set_modes(folder: &Path, mode: u32) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        match path.is_dir() {
            true => set_modes(&path, mode),
            false => {
                let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
                std::fs::set_permissions(&path, mode).expect("sets the mode");
            }
        }
    }
}

/// The value of a query parameter, decoded.
fn parameter(target: &str, name: &str) -> Option<String> {
    let query = target.split_once('?')?.1;
    let value = query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{name}=")))?;
    let mut decoded = Vec::new();
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
                decoded.push(u8::from_str_radix(hex, 16).ok()?);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}

fn answer(state: &Mutex<State>, mut stream: TcpStream) {
    let Some((method, target, authorization, body)) = request(&mut stream) else {
        return;
    };
    let mut state = state.lock().expect("the state");
    let path = target.split('?').next().unwrap_or_default().to_owned();
    state.calls.push(format!("{method} {path}"));
    if path.starts_with("/v2/") {
        let value = match path.as_str() {
            "/v2/tool/manifests/1" => json!({"manifests": [
                {"digest": "sha256:aa", "platform": {"os": "linux", "architecture": "arm64"}},
                {"digest": "sha256:bb", "platform": {"os": "linux", "architecture": "amd64"}},
            ]}),
            "/v2/tool/manifests/sha256:aa" => json!({"config": {"digest": "sha256:cc"}}),
            "/v2/tool/blobs/sha256:cc" => json!({"os": "linux", "architecture": "arm64",
                "config": {"Entrypoint": ["env", "FROM_ENTRYPOINT=arm"], "Cmd": [], "User": "1000"}}),
            "/v2/secondary/manifests/1" => json!({"manifests": [
                {"digest": "sha256:dd", "platform": {"os": "linux", "architecture": "arm64"}},
                {"digest": "sha256:ee", "platform": {"os": "linux", "architecture": "amd64"}},
            ]}),
            "/v2/secondary/manifests/sha256:dd" => json!({"config": {"digest": "sha256:ff"}}),
            "/v2/secondary/manifests/sha256:ee" => json!({"config": {"digest": "sha256:gg"}}),
            "/v2/secondary/blobs/sha256:ff" => json!({"os": "linux", "architecture": "arm64",
                "config": {"Entrypoint": ["env", "SECONDARY_PLATFORM=arm"],
                    "Cmd": ["/bin/bash", "-c", "echo $SECONDARY_PLATFORM-arm-default > secondary.txt"]}}),
            "/v2/secondary/blobs/sha256:gg" => json!({"os": "linux", "architecture": "amd64",
                "config": {"Entrypoint": ["env", "SECONDARY_PLATFORM=amd"],
                    "Cmd": ["/bin/bash", "-c", "echo $SECONDARY_PLATFORM-amd-default > secondary.txt"]}}),
            _ => return reply(&mut stream, "404 Not Found", "application/json", "{}"),
        };
        return reply(
            &mut stream,
            "200 OK",
            "application/json",
            &value.to_string(),
        );
    }
    if authorization.as_deref() != Some(&format!("Bearer {TOKEN}")) {
        let status =
            json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "code": 401});
        return reply(
            &mut stream,
            "401 Unauthorized",
            "application/json",
            &status.to_string(),
        );
    }
    let folder = state.folder.clone();
    match (method.as_str(), path.as_str()) {
        ("POST", JOBS) => {
            let mut job: Value = serde_json::from_str(&body).expect("a Job");
            if folder.join("drop-resources").exists()
                || (folder.join("drop-created-resources").exists()
                    && parameter(&target, "dryRun").is_none())
            {
                job["spec"]["template"]["spec"]
                    .as_object_mut()
                    .unwrap()
                    .remove("resources");
            }
            if parameter(&target, "dryRun").as_deref() == Some("All") {
                return reply(
                    &mut stream,
                    "201 Created",
                    "application/json",
                    &job.to_string(),
                );
            }
            job["metadata"]["uid"] = json!(format!("accepted-{}", state.submitted.len()));
            state.submitted.push(job.clone());
            let name = job["metadata"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let running = if job["spec"]["suspend"] == true {
                Running {
                    label: job["metadata"]["labels"][LABEL].as_str().unwrap().into(),
                    process: 0,
                    deleted: false,
                    containers: 0,
                    init: Vec::new(),
                }
            } else {
                start(&folder, &job)
            };
            state.jobs.insert(name, running);
            if folder.join("lose-submit").exists() {
                return;
            }
            reply(
                &mut stream,
                "201 Created",
                "application/json",
                &job.to_string(),
            );
        }
        ("PATCH", job) if job.starts_with(&format!("{JOBS}/")) => {
            let name = job.rsplit('/').next().unwrap();
            let patch: Value = serde_json::from_str(&body).unwrap();
            let job = state
                .submitted
                .iter_mut()
                .find(|job| job["metadata"]["name"] == name)
                .unwrap();
            assert_eq!(patch["metadata"]["uid"], job["metadata"]["uid"]);
            job["spec"]["suspend"] = patch["spec"]["suspend"].clone();
            let job = job.clone();
            let running = start(&folder, &job);
            state.jobs.insert(name.into(), running);
            reply(&mut stream, "200 OK", "application/json", &job.to_string());
        }
        ("GET", job) if job.starts_with(&format!("{JOBS}/")) => {
            let name = job.rsplit('/').next().unwrap_or_default();
            if state.jobs.get(name).is_some_and(|running| !running.deleted) {
                let job = state
                    .submitted
                    .iter()
                    .find(|job| job["metadata"]["name"] == name)
                    .unwrap();
                return reply(&mut stream, "200 OK", "application/json", &job.to_string());
            }
            let status = json!({"kind":"Status","apiVersion":"v1","status":"Failure","code":404,
                "reason":"NotFound","message":format!("Job {name} was not found")});
            reply(
                &mut stream,
                "404 Not Found",
                "application/json",
                &status.to_string(),
            );
        }
        ("GET", PODS) => {
            let selector = parameter(&target, "labelSelector").unwrap_or_default();
            let (key, value) = selector.split_once('=').unwrap_or_default();
            let items: Vec<Value> = (state.jobs.iter())
                .filter(|(name, running)| {
                    let label = if key == "job-name" {
                        name.as_str()
                    } else {
                        &running.label
                    };
                    // A file `quota` keeps the Job controller from making pods.
                    !running.deleted
                        && running.process != 0
                        && label == value
                        && !folder.join("quota").exists()
                })
                .map(|(name, running)| pod(&folder, name, running))
                .collect();
            let list =
                json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": items});
            reply(&mut stream, "200 OK", "application/json", &list.to_string());
        }
        // A file `forbidden` denies the right to list events.
        ("GET", EVENTS) if folder.join("forbidden").exists() => {
            let status = json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                "message": "events is forbidden: cannot list resource \"events\"",
                "reason": "Forbidden", "code": 403});
            reply(
                &mut stream,
                "403 Forbidden",
                "application/json",
                &status.to_string(),
            );
        }
        ("GET", EVENTS) => {
            // The events of the file `events.json` that match every field of the selector.
            let selector = parameter(&target, "fieldSelector").unwrap_or_default();
            let events = std::fs::read(folder.join("events.json")).unwrap_or_default();
            let events: Vec<Value> = serde_json::from_slice(&events).unwrap_or_default();
            let items: Vec<Value> = (events.into_iter())
                .filter(|event| {
                    selector.split(',').all(|pair| {
                        let (key, value) = pair.split_once('=').unwrap_or_default();
                        let field = key.split('.').fold(event, |value, part| &value[part]);
                        field.as_str() == Some(value)
                    })
                })
                .collect();
            let list =
                json!({"apiVersion": "v1", "kind": "EventList", "metadata": {}, "items": items});
            reply(&mut stream, "200 OK", "application/json", &list.to_string());
        }
        ("GET", log) if log.starts_with(PODS) && log.ends_with("/log") => {
            let pod = log
                .trim_end_matches("/log")
                .rsplit('/')
                .next()
                .unwrap_or_default();
            let name = pod.trim_end_matches("-pod");
            let text = std::fs::read_to_string(folder.join(format!("{name}.log")));
            reply(
                &mut stream,
                "200 OK",
                "text/plain",
                &text.unwrap_or_default(),
            );
        }
        ("POST", POLICIES) => {
            let mut policy: Value = serde_json::from_str(&body).expect("a NetworkPolicy");
            let name = policy["metadata"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if state.policies.contains_key(&name) {
                let status = json!({"kind": "Status", "apiVersion": "v1", "code": 409,
                    "status": "Failure", "reason": "AlreadyExists", "metadata": {}});
                reply(
                    &mut stream,
                    "409 Conflict",
                    "application/json",
                    &status.to_string(),
                );
                return;
            }
            policy["metadata"]["uid"] = json!(format!("policy-{}", state.calls.len()));
            state.policies.insert(name, policy.clone());
            reply(
                &mut stream,
                "201 Created",
                "application/json",
                &policy.to_string(),
            );
        }
        ("GET", policy) if policy.starts_with(&format!("{POLICIES}/")) => {
            let name = policy.rsplit('/').next().unwrap_or_default();
            match state.policies.get(name) {
                Some(found) => reply(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    &found.to_string(),
                ),
                None => {
                    let status = json!({"kind": "Status", "apiVersion": "v1", "code": 404,
                        "status": "Failure", "reason": "NotFound", "metadata": {}});
                    reply(
                        &mut stream,
                        "404 Not Found",
                        "application/json",
                        &status.to_string(),
                    );
                }
            }
        }
        ("DELETE", policy) if policy.starts_with(&format!("{POLICIES}/")) => {
            let name = policy.rsplit('/').next().unwrap_or_default();
            let wanted: Value = serde_json::from_str(&body).unwrap_or_default();
            let wanted = wanted["preconditions"]["uid"].as_str();
            let found = state
                .policies
                .get(name)
                .map(|found| found["metadata"]["uid"].clone());
            let (line, code, word) = match found {
                Some(uid) if wanted.is_some_and(|wanted| uid != wanted) => {
                    ("409 Conflict", 409, "Failure")
                }
                Some(_) => {
                    state.policies.remove(name);
                    ("200 OK", 200, "Success")
                }
                None => ("404 Not Found", 404, "Failure"),
            };
            let status = json!({"kind": "Status", "apiVersion": "v1", "code": code,
                "status": word, "metadata": {}});
            reply(&mut stream, line, "application/json", &status.to_string());
        }
        ("DELETE", job) if job.starts_with(JOBS) => {
            // A file `break-staging` names a folder whose files cannot be read from then on.
            if let Ok(broken) = std::fs::read_to_string(folder.join("break-staging")) {
                unreadable(Path::new(&broken));
            }
            let name = job.rsplit('/').next().unwrap_or_default().to_owned();
            if let Some(running) = state.jobs.get_mut(&name) {
                running.deleted = !folder.join("delay-delete").exists();
                if running.process != 0 {
                    let _ = std::process::Command::new("kill")
                        .args(["-TERM", "--", &format!("-{}", running.process)])
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
            let status =
                json!({"kind": "Status", "apiVersion": "v1", "status": "Success", "metadata": {}});
            reply(
                &mut stream,
                "200 OK",
                "application/json",
                &status.to_string(),
            );
        }
        _ => {
            let status =
                json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "code": 404});
            reply(
                &mut stream,
                "404 Not Found",
                "application/json",
                &status.to_string(),
            );
        }
    }
}

/// Starts the fake server and writes a kubeconfig for it; gives the kubeconfig and the state.
fn serve(root: &Path) -> (PathBuf, Arc<Mutex<State>>) {
    let folder = root.join("server");
    std::fs::create_dir_all(&folder).expect("makes the folder");
    let state = Arc::new(Mutex::new(State {
        folder,
        jobs: BTreeMap::new(),
        calls: Vec::new(),
        submitted: Vec::new(),
        policies: BTreeMap::new(),
    }));
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = listener.local_addr().expect("an address");
    let shared = state.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state = shared.clone();
            std::thread::spawn(move || answer(&state, stream));
        }
    });
    let kubeconfig = root.join("kubeconfig");
    let text = format!(
        "apiVersion: v1\nkind: Config\ncurrent-context: test\nclusters:\n- name: test\n  \
         cluster:\n    server: http://{address}\ncontexts:\n- name: test\n  context:\n    \
         cluster: test\n    user: test\n    namespace: {NAMESPACE}\nusers:\n- name: test\n  \
         user:\n    token: {TOKEN}\n"
    );
    std::fs::write(&kubeconfig, text).expect("writes the kubeconfig");
    (kubeconfig, state)
}

async fn backend(root: &Path) -> (KubernetesBackend, Arc<Mutex<State>>) {
    let (kubeconfig, state) = serve(root);
    let cluster = Cluster::connect(&kubeconfig, None)
        .await
        .expect("a cluster");
    assert_eq!(cluster.namespace(), NAMESPACE);
    let mut backend = KubernetesBackend::new(cluster, root.join("scratch"));
    backend.poll = Duration::from_millis(100);
    // The images of the tests are made up, so no registry gives their configs; one runs its
    // commands through an entrypoint, as Biocontainers do.
    let entrypoint = ImageConfig {
        entrypoint: vec!["env".into(), "FROM_ENTRYPOINT=yes".into()],
        cmd: Vec::new(),
        user: String::new(),
    };
    backend.configs = ImageConfigs::known([
        ("debian:stable-slim".to_owned(), ImageConfig::default()),
        ("without-shell".to_owned(), ImageConfig::default()),
        ("with-entrypoint".to_owned(), entrypoint),
    ]);
    (backend, state)
}

fn spec(image: &str, script: &str) -> TaskSpec {
    TaskSpec {
        output_manifest: None,
        run_as: None,
        format: FORMAT,
        namespace: String::new(),
        image: Some(Image {
            reference: image.into(),
            platform: None,
        }),
        arguments: vec!["/bin/bash".into(), "-c".into(), script.into()],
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

fn placement() -> Placement {
    Placement {
        cpus: 1,
        memory_bytes: Some(256 << 20),
        ..Placement::default()
    }
}

/// Waits until `ready` holds, for at most 30 seconds, as a busy machine may be slow.
async fn until(ready: impl Fn() -> bool) {
    for _ in 0..3000 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the test waited too long");
}

/// Makes a journal look an hour old, as recovery takes only a submission that old as lost.
fn age(journal: &Path) {
    let file = std::fs::File::options()
        .write(true)
        .open(journal)
        .expect("the journal");
    let time = std::time::SystemTime::now() - Duration::from_secs(3600);
    file.set_modified(time).expect("sets the time");
}

/// Whether the journal of an attempt names the UID of its accepted Job.
fn accepted(journal: &Path) -> bool {
    let record = std::fs::read(journal).ok();
    let record: Option<Value> = record.and_then(|bytes| serde_json::from_slice(&bytes).ok());
    record.is_some_and(|record| record["uid"].is_string())
}

#[tokio::test]
async fn preserves_api_errors() {
    let root = tempfile::tempdir().expect("a folder");
    let (kubeconfig, _) = serve(root.path());
    let text = std::fs::read_to_string(&kubeconfig).expect("a kubeconfig");
    std::fs::write(&kubeconfig, text.replace(TOKEN, "wrong-token")).expect("writes");
    let cluster = Cluster::connect(&kubeconfig, None)
        .await
        .expect("a cluster");
    let pods = Pods::default();
    pods.add("task").await;
    let look = pods.look("task", Duration::ZERO, &cluster, "test").await;
    assert!(
        matches!(look, Look::Unavailable(ref error) if error.contains("401")),
        "{look:?}"
    );
}

#[tokio::test]
async fn missing_is_absent() {
    let root = tempfile::tempdir().unwrap();
    let (backend, _) = backend(root.path()).await;
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        backend.cluster.jobs().get_opt("missing"),
    )
    .await;
    assert!(matches!(result, Ok(Ok(None))), "{result:?}");
}

#[tokio::test]
async fn rejects_offline_tasks() {
    let root = tempfile::tempdir().expect("a folder");
    let (backend, state) = backend(root.path()).await;
    let spec = spec("debian:stable-slim", "true");
    let staging = Staging::default();
    let placement = Placement {
        offline: true,
        ..placement()
    };
    let job = Job {
        name: "offline",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let result = backend.run(job, &CancellationToken::new()).await;
    assert!(
        matches!(&result, Err(ExecutorError::Unsupported(message)) if message.contains("allowed_steps")),
        "the refusal names the setting that lets the step use the network: {result:?}"
    );
    assert!(state.lock().expect("the state").calls.is_empty());
    assert!(!backend.scratch.exists());
}

/// An offline task runs behind a NetworkPolicy of its Job, made before the Job and removed
/// once its pod is gone.
#[tokio::test]
async fn isolates_offline_tasks() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, shared) = backend(root.path()).await;
    backend.isolation = Some(Isolation {
        peers: vec![Peer::parse("192.0.2.0/24:443").expect("a peer")],
        dns: false,
    });
    let spec = spec("debian:stable-slim", "echo offline > out.txt");
    let staging = Staging::default();
    let (online, offline) = (
        placement(),
        Placement {
            offline: true,
            ..placement()
        },
    );
    let job = Job {
        name: "run-P-1-1",
        spec: &spec,
        staging: &staging,
        placement: &offline,
    };
    let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let output = std::fs::read_to_string(finished.local_path("out.txt")).expect("an output");
    assert_eq!(output, "offline\n");
    {
        let state = shared.lock().expect("the state");
        let posts: Vec<&String> = (state.calls.iter())
            .filter(|call| call.starts_with("POST"))
            .collect();
        assert_eq!(
            posts,
            [&format!("POST {POLICIES}"), &format!("POST {JOBS}")]
        );
        let name = &job_name("run-P-1-1");
        assert!(state.calls.contains(&format!("DELETE {POLICIES}/{name}")));
        assert!(state.policies.is_empty(), "the policy goes with the Job");
        let labels = &state.submitted[0]["spec"]["template"]["metadata"]["labels"];
        assert_eq!(labels[JOB], name.as_str());
    }
    // A task with network gets no policy, and its pod no label for one.
    let job = Job {
        name: "run-P-2-1",
        placement: &online,
        ..job
    };
    (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
    let state = shared.lock().expect("the state");
    assert_eq!(
        state.submitted[1]["spec"]["template"]["metadata"]["labels"].get(JOB),
        None
    );
    assert_eq!(
        (state.calls.iter())
            .filter(|call| call.contains(POLICIES))
            .count(),
        2
    );
}

#[tokio::test]
async fn returns_job_outputs() {
    let root = tempfile::tempdir().expect("a folder");
    let (backend, state) = backend(root.path()).await;
    let source = root.path().join("source/in.txt");
    std::fs::create_dir_all(source.parent().expect("a folder")).expect("makes the folder");
    std::fs::write(&source, "hello\n").expect("writes the input");
    let staging = Staging {
        inputs: vec![Staged {
            path: "in.txt".into(),
            source,
            directory: false,
            copy: false,
            executable: false,
            ..Default::default()
        }],
        ..Staging::default()
    };
    let spec = spec("debian:stable-slim", "tr a-z A-Z < in.txt > out.txt");
    let placement = placement();
    let job = Job {
        name: "run-P-1-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let output = std::fs::read_to_string(finished.local_path("out.txt")).expect("an output");
    assert_eq!(output, "HELLO\n");
    // The Job is created, its pod looked at, and the Job deleted once it ended.
    let calls = state.lock().expect("the state").calls.clone();
    assert_eq!(
        calls.first().map(String::as_str),
        Some(&*format!("POST {JOBS}"))
    );
    let deleted = format!("DELETE {JOBS}/{}", job_name("run-P-1-1"));
    assert!(calls.contains(&deleted), "{calls:?}");
    assert!(
        calls
            .last()
            .is_some_and(|call| call == &format!("GET {PODS}")),
        "{calls:?}"
    );
}

/// A NetworkPolicy of the same name that another attempt made is neither taken nor removed:
/// the attempt fails before its Job, and the policy stays.
#[tokio::test]
async fn keeps_foreign_policies() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, shared) = backend(root.path()).await;
    backend.isolation = Some(Isolation::default());
    let name = job_name("run-P-30-1");
    let foreign = json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
        "metadata": {"name": name, "uid": "foreign", "labels": {LABEL: "another-backend"}},
        "spec": {"podSelector": {"matchLabels": {JOB: "another-job"}}, "policyTypes": ["Egress"]}});
    shared
        .lock()
        .expect("the state")
        .policies
        .insert(name.clone(), foreign.clone());
    let spec = spec("debian:stable-slim", "echo offline > out.txt");
    let staging = Staging::default();
    let offline = Placement {
        offline: true,
        ..placement()
    };
    let job = Job {
        name: "run-P-30-1",
        spec: &spec,
        staging: &staging,
        placement: &offline,
    };
    let error = (backend.run(job, &CancellationToken::new()).await).expect_err("no isolation");
    assert!(error.to_string().contains("another attempt"), "{error}");
    let state = shared.lock().expect("the state");
    assert_eq!(
        state.policies.get(&name),
        Some(&foreign),
        "the policy stays"
    );
    assert!(
        !state
            .calls
            .iter()
            .any(|call| call.starts_with(&format!("POST {JOBS}")))
    );
}

/// An event about an object of the namespace.
fn event(kind: &str, name: &str, reason: &str, message: &str) -> Value {
    json!({"metadata": {"name": format!("{name}.1"), "namespace": NAMESPACE},
        "involvedObject": {"kind": kind, "name": name}, "reason": reason, "message": message,
        "count": 1})
}

#[tokio::test]
async fn waits_for_quota() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, _) = backend(root.path()).await;
    backend.start_grace = Duration::from_millis(500);
    let server = root.path().join("server");
    std::fs::write(server.join("quota"), "").expect("takes the quota");
    let (quota_job, refused_job) = (job_name("run-P-20-1"), job_name("run-P-21-1"));
    let quota = format!("pods \"{quota_job}-x\" is forbidden: exceeded quota: compute");
    let refused = format!("pods \"{refused_job}-x\" is forbidden: violates PodSecurity");
    let events = json!([
        event("Job", &quota_job, "FailedCreate", &quota),
        event("Job", &refused_job, "FailedCreate", &refused),
    ]);
    std::fs::write(server.join("events.json"), events.to_string()).expect("writes");
    let spec = spec("debian:stable-slim", "echo done > out.txt");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-P-20-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    // The Job waits for quota longer than the grace of a missing pod, until quota is free.
    let free = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        std::fs::remove_file(server.join("quota")).expect("frees the quota");
    };
    let cancel = CancellationToken::new();
    let (finished, ()) = tokio::join!(backend.run(job, &cancel), free);
    assert_eq!(finished.expect("the job ends").exit_code, Some(0));
    // A pod that a policy refuses fails with the reason of the cluster.
    std::fs::write(server.join("quota"), "").expect("takes the quota");
    let job = Job {
        name: "run-P-21-1",
        ..job
    };
    let error = (backend.run(job, &CancellationToken::new()).await).unwrap_err();
    assert!(
        error.to_string().contains("violates PodSecurity"),
        "{error}"
    );
}

#[tokio::test]
async fn waits_without_events() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, _) = backend(root.path()).await;
    backend.start_grace = Duration::from_millis(500);
    backend.unschedulable_time = Duration::from_secs(3);
    let server = root.path().join("server");
    std::fs::write(server.join("quota"), "").expect("takes the quota");
    std::fs::write(server.join("forbidden"), "").expect("denies events");
    let spec = spec("debian:stable-slim", "echo done > out.txt");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-P-23-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    // Without events the Job waits past the start grace, as for quota.
    let free = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        std::fs::remove_file(server.join("quota")).expect("frees the quota");
    };
    let cancel = CancellationToken::new();
    let (finished, ()) = tokio::join!(backend.run(job, &cancel), free);
    assert_eq!(finished.expect("the job ends").exit_code, Some(0));
    // A Job that never gets a pod fails after the time of an unschedulable pod.
    std::fs::write(server.join("quota"), "").expect("takes the quota");
    let job = Job {
        name: "run-P-24-1",
        ..job
    };
    let begun = std::time::Instant::now();
    let error = (backend.run(job, &CancellationToken::new()).await).unwrap_err();
    assert!(error.to_string().contains("cannot be listed"), "{error}");
    assert!(
        begun.elapsed() >= Duration::from_secs(3),
        "{:?}",
        begun.elapsed()
    );
}

#[tokio::test]
async fn fails_unschedulable_pods() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, _) = backend(root.path()).await;
    backend.unschedulable_time = Duration::from_secs(1);
    let server = root.path().join("server");
    std::fs::write(server.join("unschedulable"), "").expect("fills the nodes");
    // One scale-up for the pod gives it the time once more.
    let scaled = "pod triggered scale-up: [{pool 1->2 (max: 3)}]";
    let events = json!([event(
        "Pod",
        &format!("{}-pod", job_name("run-P-22-1")),
        "TriggeredScaleUp",
        scaled
    )]);
    std::fs::write(server.join("events.json"), events.to_string()).expect("writes");
    let spec = spec("debian:stable-slim", "echo done > out.txt");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-P-22-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let begun = std::time::Instant::now();
    let error = (backend.run(job, &CancellationToken::new()).await).unwrap_err();
    let expected = "the pod cannot be scheduled: 0/3 nodes are available: 3 Insufficient memory.";
    assert!(error.to_string().contains(expected), "{error}");
    assert!(
        begun.elapsed() >= Duration::from_secs(2),
        "{:?}",
        begun.elapsed()
    );
}

#[tokio::test]
async fn daemons_use_checks() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, _) = backend(root.path()).await;
    backend.unschedulable_time = Duration::from_secs(1);
    let mut spec = spec("debian:stable-slim", "sleep 30");
    spec.outputs.clear();
    let daemon = EnvironmentValue::Literal("{}".into());
    (spec.environment).insert(executor::daemon::DAEMON_ENV.into(), daemon);
    let (staging, placement) = (Staging::default(), placement());
    let job = |name| Job {
        name,
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let cancel = CancellationToken::new();
    let served = backend.run(job("run-D-1-1"), &cancel).await;
    assert_eq!(
        served.expect("a ready daemon").address.as_deref(),
        Some("10.0.0.7")
    );
    cancel.cancel();
    let released = tokio::time::timeout(Duration::from_secs(30), backend.release()).await;
    released.expect("the daemon stops");
    // A daemon without a node fails as any pod does, instead of waiting for ever.
    let server = root.path().join("server");
    std::fs::write(server.join("unschedulable"), "").expect("fills the nodes");
    let cancel = CancellationToken::new();
    let running = backend.run(job("run-D-2-1"), &cancel);
    let waited = tokio::time::timeout(Duration::from_secs(30), running).await;
    let error = waited.expect("the daemon does not hang").unwrap_err();
    assert!(error.to_string().contains("cannot be scheduled"), "{error}");
    let released = tokio::time::timeout(Duration::from_secs(30), backend.release()).await;
    released.expect("the failed daemon stops");
}

#[tokio::test]
async fn uses_image_entrypoint() {
    let root = tempfile::tempdir().expect("a folder");
    let (backend, _) = backend(root.path()).await;
    let spec = spec("with-entrypoint", "echo $FROM_ENTRYPOINT > out.txt");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-P-5-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let output = std::fs::read_to_string(finished.local_path("out.txt")).expect("an output");
    assert_eq!(output, "yes\n");
}

#[tokio::test]
async fn binds_selected_platform() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let config = std::fs::read_to_string(root.path().join("kubeconfig")).unwrap();
    let address = config
        .lines()
        .find_map(|line| line.trim().strip_prefix("server: http://"))
        .unwrap();
    let reference = format!("localhost:{}/tool", address.rsplit(':').next().unwrap());
    let mut spec = spec(&format!("{reference}:1"), "echo $FROM_ENTRYPOINT > out.txt");
    spec.image.as_mut().unwrap().platform = Some("linux/arm64".into());
    let mut placement = placement();
    // The pod options of the task come after the arch selector of uwe, which wins.
    let pod = json!([{"nodeSelector": "kubernetes.io/arch=amd64,disktype=ssd"},
                     {"priorityClassName": "high"}]);
    placement.options.insert("pod".into(), pod);
    let staging = Staging::default();
    let job = Job {
        name: "platform",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let finished = backend.run(job, &CancellationToken::new()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(finished.local_path("out.txt")).unwrap(),
        "arm\n"
    );
    let state = state.lock().unwrap();
    let pod = &state.submitted[0]["spec"]["template"]["spec"];
    assert_eq!(
        pod["containers"][0]["image"],
        format!("{reference}@sha256:aa")
    );
    assert_eq!(pod["nodeSelector"]["kubernetes.io/arch"], "arm64");
    assert_eq!(pod["nodeSelector"]["kubernetes.io/os"], "linux");
    assert_eq!(pod["nodeSelector"]["disktype"], "ssd");
    assert_eq!(pod["priorityClassName"], "high");
}

#[tokio::test]
async fn inherits_pod_platform() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let config = std::fs::read_to_string(root.path().join("kubeconfig")).unwrap();
    let address = config
        .lines()
        .find_map(|line| line.trim().strip_prefix("server: http://"))
        .unwrap();
    let registry = format!("localhost:{}", address.rsplit(':').next().unwrap());
    let mut spec = spec(&format!("{registry}/tool:1"), "true");
    let main = Image {
        reference: format!("{registry}/tool:1"),
        platform: Some("linux/arm64".into()),
    };
    spec.containers = vec![
        ContainerSpec {
            service: false,
            name: "main".into(),
            image: Some(main),
            replaces_entrypoint: false,
            arguments: vec![
                "/bin/bash".into(),
                "-c".into(),
                "cat secondary.txt > out.txt".into(),
            ],
            workdir: None,
            environment: BTreeMap::new(),
            after: vec!["secondary".into()],
            attempts: 1,
        },
        ContainerSpec {
            service: false,
            name: "secondary".into(),
            image: Some(Image {
                reference: format!("{registry}/secondary:1"),
                platform: None,
            }),
            replaces_entrypoint: false,
            arguments: Vec::new(),
            workdir: None,
            environment: BTreeMap::new(),
            after: Vec::new(),
            attempts: 1,
        },
    ];
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "mixed-platform",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let finished = backend.run(job, &CancellationToken::new()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(finished.local_path("out.txt")).unwrap(),
        "arm-arm-default\n"
    );
    {
        let state = state.lock().unwrap();
        let pod = &state.submitted[0]["spec"]["template"]["spec"];
        assert_eq!(
            pod["containers"][1]["image"],
            format!("{registry}/secondary@sha256:dd")
        );
        assert_eq!(pod["nodeSelector"]["kubernetes.io/arch"], "arm64");
        assert!(
            !state
                .calls
                .iter()
                .any(|call| call.contains("sha256:ee") || call.contains("sha256:gg"))
        );
    }
    spec.containers[1].image.as_mut().unwrap().platform = Some("linux/amd64".into());
    let job = Job {
        name: "conflicting-platform",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    assert!(matches!(
        backend.run(job, &CancellationToken::new()).await,
        Err(ExecutorError::Unsupported(_))
    ));
    assert_eq!(state.lock().unwrap().submitted.len(), 1);
}

#[tokio::test]
async fn rejects_gpu_groups() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let mut spec = spec("debian:stable-slim", "true");
    spec.containers = ["debian:stable-slim", "with-entrypoint"]
        .into_iter()
        .enumerate()
        .map(|(index, image)| ContainerSpec {
            service: false,
            replaces_entrypoint: true,
            name: format!("container-{index}"),
            image: Some(Image {
                reference: image.into(),
                platform: None,
            }),
            arguments: vec!["true".into()],
            workdir: None,
            environment: BTreeMap::new(),
            after: Vec::new(),
            attempts: 1,
        })
        .collect();
    let staging = Staging::default();
    let mut placement = placement();
    placement.accelerators.push(task_model::Accelerator {
        count: 1,
        kind: None,
    });
    let job = Job {
        name: "gpu-groups",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    assert!(matches!(
        backend.run(job, &CancellationToken::new()).await,
        Err(ExecutorError::Unsupported(_))
    ));
    assert!(state.lock().unwrap().submitted.is_empty());
    assert!(!backend.scratch.join("gpu-groups").exists());
}

#[tokio::test]
async fn reports_tool_failures() {
    let root = tempfile::tempdir().expect("a folder");
    let (backend, _) = backend(root.path()).await;
    let spec = spec("debian:stable-slim", "echo broken >&2; exit 3");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-P-2-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
    assert_eq!(finished.exit_code, Some(3));
    let stderr = std::fs::read_to_string(finished.stderr()).expect("the standard error");
    assert_eq!(stderr, "broken\n");
}

#[tokio::test]
async fn reports_wrapper_failures() {
    let root = tempfile::tempdir().expect("a folder");
    let (backend, _) = backend(root.path()).await;
    let spec = spec("without-shell", "true");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-P-3-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = (backend.run(job, &CancellationToken::new()).await).expect_err("a failure");
    assert!(error.retryable(), "{error}");
    assert!(error.to_string().contains("\"sh\": not found"), "{error}");
}

#[tokio::test]
async fn cancelled_jobs_stop() {
    let root = tempfile::tempdir().expect("a folder");
    let (backend, state) = backend(root.path()).await;
    let spec = spec("debian:stable-slim", "sleep 30");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-P-4-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let cancel = CancellationToken::new();
    let journal = backend.scratch.join("run-P-4-1/remote.json");
    let stopper = async {
        until(|| accepted(&journal)).await;
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(backend.run(job, &cancel), stopper);
    assert!(
        matches!(result, Err(ExecutorError::Cancelled)),
        "{result:?}"
    );
    let state = state.lock().expect("the state");
    assert!(state.jobs[&job_name("run-P-4-1")].deleted);
    assert!(!root.path().join("scratch/run-P-4-1").exists());
}

#[tokio::test]
async fn recovers_lost_submissions() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    std::fs::write(root.path().join("server/lose-submit"), "").unwrap();
    let spec = spec("debian:stable-slim", "true");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "ambiguous",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = backend
        .run(job, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(!error.retryable());
    let journal = backend.scratch.join("ambiguous/remote.json");
    let mut record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    assert!(record["uid"].is_null());
    assert_eq!(state.lock().unwrap().submitted.len(), 1);
    record["owner"] = json!(0);
    std::fs::write(&journal, record.to_string()).unwrap();
    let blocked = Job {
        name: "blocked",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    // A submission this young may still come; recovery leaves it for now.
    std::fs::remove_file(root.path().join("server/lose-submit")).unwrap();
    backend.reconcile().await.unwrap();
    assert!(journal.exists(), "a young submission stays");
    // Recovery finds the Job by its name and label, removes it, and the next run goes on.
    age(&journal);
    let finished = backend.run(blocked, &CancellationToken::new()).await;
    assert_eq!(finished.expect("the job ends").exit_code, Some(0));
    assert!(!journal.exists());
    assert_eq!(state.lock().unwrap().submitted.len(), 2);
    assert!(state.lock().unwrap().jobs["uwe-ambiguous"].deleted);
    // A Job that the cluster never took is lost, and blocks nothing.
    let never = backend.scratch.join("never");
    std::fs::create_dir_all(&never).unwrap();
    std::fs::write(never.join("remote.lock"), "").unwrap();
    record["name"] = json!("uwe-never");
    std::fs::write(never.join("remote.json"), record.to_string()).unwrap();
    std::fs::write(backend.scratch.join("remote-pending/never"), "").unwrap();
    age(&never.join("remote.json"));
    backend.reconcile().await.unwrap();
    assert!(!never.join("remote.json").exists());
}

#[tokio::test]
async fn recovers_dropped_attempts() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let old_spec = spec("debian:stable-slim", "sleep 30");
    let (staging, placement) = (Staging::default(), placement());
    let old = Job {
        name: "orphan",
        spec: &old_spec,
        staging: &staging,
        placement: &placement,
    };
    let journal = backend.scratch.join("orphan/remote.json");
    let cancel = CancellationToken::new();
    tokio::select! {
        result = backend.run(old, &cancel) => panic!("{result:?}"),
        () = until(|| accepted(&journal)) => {}
    }
    let record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    assert_eq!(record["owner"], json!(std::process::id()));

    let next_spec = spec("debian:stable-slim", "echo next > out.txt");
    let next = Job {
        name: "next",
        spec: &next_spec,
        staging: &staging,
        placement: &placement,
    };
    backend.run(next, &CancellationToken::new()).await.unwrap();
    // A process that another test starts may hold a copy of the lock for a moment, and then
    // the orphan looks alive; a later admission recovers it.
    for _ in 0..100 {
        if state.lock().unwrap().jobs["uwe-orphan"].deleted {
            break;
        }
        backend.reconcile().await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let state = state.lock().unwrap();
    assert!(state.jobs["uwe-orphan"].deleted);
    assert_eq!(state.submitted.len(), 2);
}

#[tokio::test]
async fn transfers_locked_ownership() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let spec = spec("debian:stable-slim", "sleep 30");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "relocated",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let journal = backend.scratch.join("relocated/remote.json");
    let cancel = CancellationToken::new();
    tokio::select! {
        result = backend.run(job, &cancel) => panic!("{result:?}"),
        () = until(|| accepted(&journal)) => {}
    }
    let mut record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    record["host"] = json!("previous-node-boot");
    std::fs::write(&journal, record.to_string()).unwrap();
    let lock = std::fs::File::options()
        .write(true)
        .open(journal.with_file_name("remote.lock"))
        .unwrap();
    lock.lock().unwrap();
    let recovered = KubernetesBackend::new(backend.cluster.clone(), backend.scratch.clone());
    recovered.reconcile().await.unwrap();
    assert!(journal.exists());
    assert!(!state.lock().unwrap().jobs["uwe-relocated"].deleted);
    lock.unlock().unwrap();
    recovered.reconcile().await.unwrap();
    assert!(!journal.exists());
    assert!(state.lock().unwrap().jobs["uwe-relocated"].deleted);
}

#[tokio::test]
async fn supplied_client_executes() {
    let root = tempfile::tempdir().unwrap();
    let (mut backend, _) = backend(root.path()).await;
    let file = kube::config::Kubeconfig::read_from(root.path().join("kubeconfig")).unwrap();
    let config = kube::Config::from_custom_kubeconfig(file, &Default::default())
        .await
        .unwrap();
    let client = kube::Client::try_from(config).unwrap();
    backend.cluster = Cluster::new(client, NAMESPACE.into(), backend.cluster.server().into());
    let spec = spec("debian:stable-slim", "echo supplied > out.txt");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "supplied",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    assert_eq!(
        backend
            .run(job, &CancellationToken::new())
            .await
            .unwrap()
            .exit_code,
        Some(0)
    );
}

#[tokio::test]
async fn preserves_active_siblings() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    // The active task ends once the sibling ended.
    let go = root.path().join("go");
    let wait = format!(
        "until [ -e {} ]; do sleep 0.05; done; echo active > out.txt",
        quote(&go.to_string_lossy())
    );
    let active_spec = spec("debian:stable-slim", &wait);
    let next_spec = spec("debian:stable-slim", "echo next > out.txt");
    let (staging, placement, cancel) = (Staging::default(), placement(), CancellationToken::new());
    let active = Job {
        name: "active",
        spec: &active_spec,
        staging: &staging,
        placement: &placement,
    };
    let journal = backend.scratch.join("active/remote.json");
    let next = async {
        until(|| accepted(&journal)).await;
        let next = Job {
            name: "sibling",
            spec: &next_spec,
            staging: &staging,
            placement: &placement,
        };
        let result = backend.run(next, &cancel).await;
        assert!(!state.lock().unwrap().jobs["uwe-active"].deleted);
        std::fs::write(&go, "").unwrap();
        result
    };
    let (active, next) = tokio::join!(backend.run(active, &cancel), next);
    active.unwrap();
    next.unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.submitted.len(), 2);
}

#[tokio::test]
async fn cancellation_prevents_submission() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let spec = spec("debian:stable-slim", "true");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "cancelled-before-admission",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        backend.run(job, &cancel).await,
        Err(ExecutorError::Cancelled)
    ));
    assert!(state.lock().unwrap().submitted.is_empty());
}

#[tokio::test]
async fn recovery_waits_removal() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let spec = spec("debian:stable-slim", "sleep 30");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "recover",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let journal = backend.scratch.join("recover/remote.json");
    let cancel = CancellationToken::new();
    tokio::select! {
        result = backend.run(job, &cancel) => panic!("{result:?}"),
        () = until(|| accepted(&journal)) => {}
    }
    let mut record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    let uid = record["uid"].clone();
    record["owner"] = json!(0);
    std::fs::write(&journal, record.to_string()).unwrap();
    state.lock().unwrap().submitted[0]["metadata"]["uid"] = json!("replacement");
    let recovered = KubernetesBackend::new(backend.cluster.clone(), backend.scratch.clone());
    let error = recovered.reconcile().await.unwrap_err();
    assert!(error.to_string().contains("identity changed"));
    assert!(journal.is_file());
    assert!(!state.lock().unwrap().jobs["uwe-recover"].deleted);
    state.lock().unwrap().submitted[0]["metadata"]["uid"] = uid;
    std::fs::write(root.path().join("server/delay-delete"), "").unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(200), recovered.reconcile())
            .await
            .is_err()
    );
    assert!(journal.is_file());
    assert!(!state.lock().unwrap().jobs["uwe-recover"].deleted);
    std::fs::remove_file(root.path().join("server/delay-delete")).unwrap();
    recovered.reconcile().await.unwrap();
    assert!(!journal.exists());
    assert!(state.lock().unwrap().jobs["uwe-recover"].deleted);
}

#[tokio::test]
async fn failure_retains_scratch() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let delay = root.path().join("server/delay-delete");
    std::fs::write(&delay, "").unwrap();
    let mut spec = spec("debian:stable-slim", "true");
    spec.containers = ["without-shell", "debian:stable-slim"]
        .into_iter()
        .enumerate()
        .map(|(index, image)| ContainerSpec {
            service: false,
            name: format!("container-{index}"),
            image: Some(Image {
                reference: image.into(),
                platform: None,
            }),
            replaces_entrypoint: true,
            arguments: vec!["/bin/bash".into(), "-c".into(), "sleep 30".into()],
            workdir: None,
            environment: BTreeMap::new(),
            after: Vec::new(),
            attempts: 1,
        })
        .collect();
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "siblings",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let cancel = CancellationToken::new();
    let run = backend.run(job, &cancel);
    let confirm = async {
        // The backend asked to remove the failed Job, which the server keeps for now.
        until(|| (state.lock().unwrap().calls.iter()).any(|call| call.starts_with("DELETE"))).await;
        assert!(backend.scratch.join("siblings/remote.json").is_file());
        assert!(backend.scratch.join("siblings/control").is_dir());
        assert!(!state.lock().unwrap().jobs["uwe-siblings"].deleted);
        std::fs::remove_file(&delay).unwrap();
    };
    let (result, ()) = tokio::join!(run, confirm);
    assert!(result.is_err());
    assert!(!backend.scratch.join("siblings").exists());
    assert!(state.lock().unwrap().jobs["uwe-siblings"].deleted);
}

#[tokio::test]
async fn rejects_missing_kubeconfig() {
    let root = tempfile::tempdir().expect("a folder");
    let missing = root.path().join("missing.yaml");
    let error = Cluster::connect(&missing, None)
        .await
        .expect_err("an error");
    assert!(error.contains("missing.yaml"), "{error}");
}

#[tokio::test]
async fn containers_share_pod() {
    let root = tempfile::tempdir().expect("a folder");
    let (backend, state) = backend(root.path()).await;
    let container = |name: &str, image: &str, script: &str, after: &[&str]| ContainerSpec {
        service: false,
        replaces_entrypoint: false,
        name: name.into(),
        image: Some(Image {
            reference: image.into(),
            platform: None,
        }),
        arguments: vec!["/bin/bash".into(), "-c".into(), script.into()],
        workdir: None,
        environment: BTreeMap::new(),
        after: after.iter().map(|name| (*name).to_owned()).collect(),
        attempts: 1,
    };
    let mut spec = spec("debian:stable-slim", "cat first.txt > out.txt");
    spec.containers = vec![
        container(
            "main",
            "debian:stable-slim",
            "cat first.txt > out.txt",
            &["first"],
        ),
        container(
            "first",
            "with-entrypoint",
            "echo $FROM_ENTRYPOINT > first.txt",
            &[],
        ),
    ];
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-S-1-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let output = std::fs::read_to_string(finished.local_path("out.txt")).expect("an output");
    assert_eq!(output, "yes\n");
    let state = state.lock().expect("the state");
    let calls = &state.calls;
    let created = calls.iter().filter(|call| call.starts_with("POST")).count();
    assert_eq!(created, 2, "{calls:?}");
    assert_eq!(state.submitted.len(), 1);
    assert_eq!(state.submitted[0]["metadata"]["uid"], "accepted-0");
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("PATCH"))
            .count(),
        1
    );
    let control = finished.root.join(executor::CONTROL);
    let ended = executor::containers::ended(&spec, &control);
    let codes: Vec<Option<i32>> = ended.iter().map(|ended| ended.exit_code).collect();
    assert_eq!(codes, [Some(0), Some(0)]);
}

/// Runs a task with object-store staging, with the helper as an image volume, copied by an
/// init container or downloaded from the staging root, and with the credentials of a Secret and
/// a cleanup, on a node whose folder of the attempt goes away with the pod.
#[tokio::test]
async fn stages_through_objects() {
    // The fourth runs as the user of its image, which may differ from the helper.
    let variants = [
        (true, false, false, false),
        (false, false, false, false),
        (true, true, false, false),
        (false, false, true, false),
        (false, false, false, true),
    ];
    for (image_volume, credentials, open, upload) in variants {
        let root = tempfile::tempdir().expect("a folder");
        let (mut backend, state) = backend(root.path()).await;
        // The pod starts this test program as the helper, which runs `stage_helper`.
        let program = std::env::current_exe().expect("this program");
        let script = format!(
            "#!/bin/sh\nIFS=$(printf '\\037')\nUWE_TEST_STAGE=\"$*\" exec {} --exact \
             stage_helper --nocapture --test-threads=1\n",
            quote(&program.to_string_lossy())
        );
        let helper = root.path().join("server/helper");
        std::fs::write(&helper, &script).expect("writes the helper");
        let digest = task_model::Digest::sha256(script.as_bytes());
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&helper, mode).expect("runs");
        let staging_root = root.path().join("staging");
        let objects = match credentials {
            false => content_store::Store::local(&staging_root).expect("a store"),
            true => {
                // The pods reach the staging root as `s3://staging` through a folder provider.
                std::fs::create_dir_all(&staging_root).expect("makes the folder");
                let path = staging_root.to_string_lossy();
                let operator = opendal::Operator::new(opendal::services::Fs::default().root(&path));
                let providers = format!(
                    "[storage.staging]\ntype = \"folder\"\npath = {path:?}\n\
                     prefixes = [\"s3://staging/\"]\n"
                );
                let keys = json!({executor::helper::STORAGE: providers}).to_string();
                std::fs::write(root.path().join("server/secret-staging"), keys).expect("writes");
                let objects = operator.expect("an operator");
                content_store::Store::remote(objects, "s3://staging").expect("a store")
            }
        };
        backend.remote = Some(PodStaging {
            stage: RemoteStage {
                objects,
                expiry: Duration::from_secs(600),
                max_outputs: 4,
                credentials,
                cleanup: credentials,
                multipart: None,
            },
            via: Via::Helper(Helper {
                image: match upload {
                    false => "uwe-helper:test".into(),
                    true => kubernetes_executor::DOWNLOAD_IMAGE.into(),
                },
                image_volume,
                secret: credentials.then(|| "staging".into()),
                binary: upload.then(|| Binary {
                    digest: digest.clone(),
                    file: helper.clone(),
                    machine: Machine::Arm64,
                    uploaded: Default::default(),
                }),
            }),
        });
        let source = root.path().join("source/in.txt");
        std::fs::create_dir_all(source.parent().expect("a folder")).expect("makes the folder");
        std::fs::write(&source, "hello\n").expect("writes the input");
        let staging = Staging {
            inputs: vec![Staged {
                path: "in.txt".into(),
                source,
                ..Default::default()
            }],
            ..Staging::default()
        };
        // A task that runs as its image says starts where the image says.
        let script =
            "cd \"$WORK\" && tr a-z A-Z < in.txt > out.txt && stat -c %a in.txt >> out.txt";
        let mut spec = spec("debian:stable-slim", script);
        spec.run_as = open.then_some(RunAs::default());
        (spec.environment).insert("WORK".into(), EnvironmentValue::WorkDirectory);
        let placement = placement();
        let job = Job {
            name: "run-P-1-1",
            spec: &spec,
            staging: &staging,
            placement: &placement,
        };
        let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
        assert_eq!(finished.exit_code, Some(0));
        let output = std::fs::read_to_string(finished.local_path("out.txt")).expect("an output");
        let mode = if open { 666 } else { 644 };
        assert_eq!(output, format!("HELLO\n{mode}\n"));
        let submitted = state.lock().expect("the state").submitted[0].clone();
        let pod = &submitted["spec"]["template"]["spec"];
        let names: Vec<&str> = (pod["initContainers"].as_array().expect("init containers"))
            .iter()
            .map(|container| container["name"].as_str().unwrap_or_default())
            .collect();
        let volumes = pod["volumes"].as_array().expect("volumes");
        let helper = volumes.iter().find(|volume| volume["name"] == "helper");
        let helper = helper.expect("the helper volume");
        match image_volume {
            true => {
                assert_eq!(names, ["stage-in"]);
                assert_eq!(helper["image"]["reference"], "uwe-helper:test");
            }
            false => {
                assert_eq!(names, ["helper", "stage-in"]);
                assert!(helper["emptyDir"].is_object());
            }
        }
        // The pod downloads the helper with Alpine, on a node of the machine of the helper.
        let arch = pod["nodeSelector"]["kubernetes.io/arch"].as_str();
        assert_eq!(arch, upload.then_some("arm64"));
        if upload {
            let init = &pod["initContainers"];
            assert_eq!(init[0]["image"], kubernetes_executor::DOWNLOAD_IMAGE);
            assert_eq!(
                init[0]["securityContext"],
                pod["containers"][0]["securityContext"]
            );
            assert_eq!(init[1]["command"][0], "/uwe-helper/uwe");
            assert_eq!(init[0]["command"][6].as_str(), Some(digest.hex()));
        }
        // The Job names the Secret, but holds none of it.
        let secret = credentials.then(|| json!([{"secretRef": {"name": "staging"}}]));
        let stage_in = pod["initContainers"]
            .as_array()
            .and_then(|list| list.last());
        let stage_in = stage_in.expect("stage-in");
        assert_eq!(stage_in.get("envFrom"), secret.as_ref());
        let plan = stage_in["command"][4].as_str().unwrap_or_default();
        assert_eq!(plan.starts_with("s3://staging/cas/"), credentials, "{plan}");
        assert_eq!(pod["containers"][0].get("envFrom"), secret.as_ref());
        assert!(!submitted.to_string().contains("storage.staging"));
        // A cleanup removes the attempt and its plan, but not its inputs.
        let objects = &backend.remote.as_ref().expect("the staging").stage.objects;
        let left = objects.objects("attempts/").await.expect("the attempts");
        assert_eq!(left.is_empty(), credentials, "{left:?}");
        let plan = plan.rsplit_once("s3://staging/").map(|(_, plan)| plan);
        let plan = plan.map(|plan| staging_root.join(plan));
        assert!(!plan.is_some_and(|plan| plan.exists()));
        let input = task_model::Digest::sha256(b"hello\n");
        assert!(objects.has_content(&input).await.expect("the input"));
        let folders = volumes.iter().find(|volume| volume["name"] == "folders");
        assert!(folders.expect("the folders")["emptyDir"].is_object());
        assert!(
            !volumes
                .iter()
                .any(|volume| volume.get("hostPath").is_some())
        );
        assert_eq!(pod["containers"][0]["image"], "debian:stable-slim");
    }
}

/// A backend whose pods get their files through a staging root in a folder, which cleans up.
async fn staged_backend(root: &Path) -> KubernetesBackend {
    staged_state(root).await.0
}

async fn staged_state(root: &Path) -> (KubernetesBackend, Arc<Mutex<State>>) {
    let (mut backend, state) = backend(root).await;
    let program = std::env::current_exe().expect("this program");
    let script = format!(
        "#!/bin/sh\nIFS=$(printf '\\037')\nUWE_TEST_STAGE=\"$*\" exec {} --exact \
         stage_helper --nocapture --test-threads=1\n",
        quote(&program.to_string_lossy())
    );
    let helper = root.join("server/helper");
    std::fs::write(&helper, &script).expect("writes the helper");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&helper, mode).expect("runs");
    let objects = content_store::Store::local(&root.join("staging")).expect("a store");
    backend.remote = Some(PodStaging {
        stage: RemoteStage {
            objects,
            expiry: Duration::from_secs(600),
            max_outputs: 4,
            credentials: false,
            cleanup: true,
            multipart: None,
        },
        via: Via::Helper(Helper {
            image: "uwe-helper:test".into(),
            image_volume: true,
            secret: None,
            binary: None,
        }),
    });
    (backend, state)
}

#[tokio::test]
async fn references_skip_upload() {
    let root = tempfile::tempdir().unwrap();
    let (mut backend, state) = staged_state(root.path()).await;
    let reference = root.path().join("database");
    std::fs::create_dir(&reference).unwrap();
    let source = reference.join("genome.fa");
    let bytes = b"reference-database-bytes\n";
    std::fs::write(&source, bytes).unwrap();
    backend.references.push(SharedVolume {
        path: reference.clone(),
        source: json!({"persistentVolumeClaim": {"claimName": "database-v1"}}),
    });
    std::fs::write(reference.join("unrequested.fa"), "other database\n").unwrap();
    backend.references.push(SharedVolume {
        path: root.path().join("unused-database"),
        source: json!({"persistentVolumeClaim": {"claimName": "missing-database"}}),
    });
    let mut spec = spec(
        "debian:stable-slim",
        r#"echo done > out.txt; echo chosen > chosen.txt; echo discarded > discarded.txt
printf '%s' '{"out":{"class":"File","path":"chosen.txt"},"ref":{"class":"File","path":"genome.fa"}}' > cwl.output.json"#,
    );
    spec.output_manifest = Some("cwl.output.json".into());
    spec.outputs.push(OutputRule {
        pattern: "cwl.output.json".into(),
    });
    let staging = Staging {
        inputs: vec![Staged {
            source,
            path: "genome.fa".into(),
            ..Staged::default()
        }],
        ..Staging::default()
    };
    let placement = placement();
    let job = Job {
        name: "reference",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let result = backend.run(job, &CancellationToken::new()).await.unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(
        std::fs::read_to_string(result.local_path("chosen.txt")).unwrap(),
        "chosen\n"
    );
    assert!(!result.local_path("discarded.txt").exists());
    assert!(!result.files.iter().any(|file| file.path == "genome.fa"));
    let stage = &backend.remote.as_ref().unwrap().stage;
    assert!(
        !stage
            .objects
            .has_content(&task_model::Digest::sha256(bytes))
            .await
            .unwrap()
    );
    let state = state.lock().unwrap();
    let pod = &state.submitted[0]["spec"]["template"]["spec"];
    assert!(
        !pod["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|volume| { volume["persistentVolumeClaim"]["claimName"] == "missing-database" })
    );
    let mounts = pod["containers"][0]["volumeMounts"].as_array().unwrap();
    assert!(mounts.iter().any(|mount| {
        mount["name"] == "reference-0"
            && mount["mountPath"]
                == result
                    .root
                    .join("work/genome.fa")
                    .to_string_lossy()
                    .as_ref()
            && mount["subPath"] == "genome.fa"
            && mount["readOnly"] == true
    }));
    assert!(mounts.iter().any(|mount| mount["mountPath"]
        == reference.join("genome.fa").to_string_lossy().as_ref()
        && mount["subPath"] == "genome.fa"
        && mount["readOnly"] == true));
    assert!(!mounts.iter().any(|mount| {
        mount["mountPath"] == reference.to_string_lossy().as_ref() || mount["name"] == "reference-1"
    }));
}

#[tokio::test]
async fn isolates_declared_references() {
    let root = tempfile::tempdir().unwrap();
    let (mut backend, state) = backend(root.path()).await;
    let reference = root.path().join("references");
    let directory = reference.join("index");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(reference.join("genome.fa"), "genome\n").unwrap();
    std::fs::write(reference.join("unrequested.fa"), "unrequested\n").unwrap();
    std::fs::write(directory.join("genome.fa"), "indexed\n").unwrap();
    std::fs::write(directory.join("genome.fa.fai"), "offset\n").unwrap();
    backend.references = vec![
        SharedVolume {
            path: reference.clone(),
            source: json!({"persistentVolumeClaim": {"claimName": "database-a"}}),
        },
        SharedVolume {
            path: root.path().join("unused"),
            source: json!({"persistentVolumeClaim": {"claimName": "missing-database-b"}}),
        },
    ];
    let spec = spec(
        "debian:stable-slim",
        "cat genome.fa index/genome.fa index/genome.fa.fai > out.txt",
    );
    let staging = Staging {
        inputs: vec![
            Staged {
                source: reference.join("genome.fa"),
                path: "genome.fa".into(),
                ..Staged::default()
            },
            Staged {
                source: directory.clone(),
                path: "index".into(),
                directory: true,
                ..Staged::default()
            },
        ],
        ..Staging::default()
    };
    let placement = placement();
    let job = Job {
        name: "references",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let result = backend.run(job, &CancellationToken::new()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(result.local_path("out.txt")).unwrap(),
        "genome\nindexed\noffset\n"
    );
    let state = state.lock().unwrap();
    let pod = &state.submitted[0]["spec"]["template"]["spec"];
    assert!(
        !pod["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|volume| { volume["persistentVolumeClaim"]["claimName"] == "missing-database-b" })
    );
    let mounts = pod["containers"][0]["volumeMounts"].as_array().unwrap();
    let declared: Vec<_> = mounts
        .iter()
        .filter(|mount| mount["name"] == "reference-0")
        .collect();
    assert_eq!(declared.len(), 2);
    assert!(declared.iter().any(|mount| {
        mount["subPath"] == "genome.fa"
            && mount["mountPath"] == reference.join("genome.fa").to_string_lossy().as_ref()
            && mount["readOnly"] == true
    }));
    assert!(declared.iter().any(|mount| {
        mount["subPath"] == "index"
            && mount["mountPath"] == directory.to_string_lossy().as_ref()
            && mount["readOnly"] == true
    }));
    assert!(!mounts.iter().any(|mount| {
        mount["mountPath"] == reference.to_string_lossy().as_ref() || mount["name"] == "reference-1"
    }));
}

#[tokio::test]
async fn rejects_hosted_credentials() {
    let root = tempfile::tempdir().unwrap();
    let mut backend = staged_backend(root.path()).await;
    backend.trusted = false;
    backend.remote.as_mut().unwrap().stage.credentials = true;
    let spec = spec("debian:stable-slim", "true");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "untrusted",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = backend
        .run(job, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("presigned or CSI"));
    assert!(!backend.scratch.join("untrusted").exists());
    backend.remote.as_mut().unwrap().stage.credentials = false;
    if let Via::Helper(helper) = &mut backend.remote.as_mut().unwrap().via {
        helper.secret = Some("reusable".into());
    }
    assert!(backend.remote.as_ref().unwrap().credentials());
}

#[tokio::test]
async fn rejects_helper_mismatch() {
    let root = tempfile::tempdir().unwrap();
    let mut backend = staged_backend(root.path()).await;
    if let Via::Helper(helper) = &mut backend.remote.as_mut().unwrap().via {
        helper.binary = Some(Binary {
            file: root.path().join("not-uploaded"),
            digest: task_model::Digest::sha256(b"helper"),
            machine: Machine::Amd64,
            uploaded: Default::default(),
        });
    }
    let mut spec = spec("debian:stable-slim", "true");
    spec.image.as_mut().unwrap().platform = Some("linux/arm64".into());
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "mismatch",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = backend
        .run(job, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("does not match task platform"));
    backend
        .remote
        .as_ref()
        .unwrap()
        .platform("linux/amd64")
        .unwrap();
}

#[tokio::test]
async fn retries_pending_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let backend = staged_backend(root.path()).await;
    let attempt = backend.scratch.join("cleanup");
    std::fs::create_dir_all(&attempt).unwrap();
    std::fs::write(attempt.join("remote.lock"), "").unwrap();
    let journal = attempt.join("remote.json");
    let record = json!({
        "backend": "Kubernetes", "host": "old-boot", "locked": true, "stopped": true,
        "server": backend.cluster.server(), "namespace": backend.cluster.namespace(),
        "staging": {"prefix": "attempts/recovery", "plan": "cas/plan", "cleanup": true,
            "root": backend.remote.as_ref().unwrap().stage.objects.url("")},
    });
    std::fs::write(&journal, record.to_string()).unwrap();
    let attempts = root.path().join("staging/attempts");
    std::fs::write(&attempts, "not a directory").unwrap();
    assert!(backend.reconcile().await.is_err());
    assert!(journal.is_file());
    assert!(backend.scratch.join("remote-pending/cleanup").exists());
    std::fs::remove_file(&attempts).unwrap();
    std::fs::create_dir_all(attempts.join("recovery")).unwrap();
    std::fs::write(attempts.join("recovery/result"), "output").unwrap();
    let plan = root.path().join("staging/cas/plan");
    std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
    std::fs::write(&plan, "plan").unwrap();
    backend.reconcile().await.unwrap();
    assert!(!journal.exists());
    assert!(!plan.exists());
    assert!(!attempts.join("recovery/result").exists());
    assert!(!backend.scratch.join("remote-pending/cleanup").exists());
}

#[tokio::test]
async fn skips_completed_history() {
    let root = tempfile::tempdir().unwrap();
    let (backend, _) = backend(root.path()).await;
    backend.reconcile().await.unwrap();
    // A post-start historical folder is deliberately invalid; only indexed journals matter.
    let old = backend.scratch.join("historical");
    std::fs::create_dir(&old).unwrap();
    std::fs::write(old.join("remote.json"), "unreadable history").unwrap();
    backend.reconcile().await.unwrap();
}

#[tokio::test]
async fn bounds_recovery_batches() {
    let root = tempfile::tempdir().unwrap();
    let (backend, _) = backend(root.path()).await;
    for index in 0..130 {
        let attempt = backend.scratch.join(index.to_string());
        std::fs::create_dir_all(&attempt).unwrap();
        std::fs::write(attempt.join("remote.lock"), "").unwrap();
        let record = json!({"backend": "Kubernetes", "locked": true, "stopped": true,
            "server": backend.cluster.server(), "namespace": backend.cluster.namespace()});
        std::fs::write(attempt.join("remote.json"), record.to_string()).unwrap();
    }
    for remaining in [66, 2, 0] {
        backend.reconcile().await.unwrap();
        assert_eq!(
            std::fs::read_dir(backend.scratch.join("remote-pending"))
                .unwrap()
                .count(),
            remaining
        );
    }
}

#[tokio::test]
async fn mounts_shared_memory() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    let mut spec = spec("debian:stable-slim", "echo shared > out.txt");
    spec.environment.insert(
        "UWE_CONTAINER_FLAGS".into(),
        EnvironmentValue::Literal(r#"{"shm":1073741824}"#.into()),
    );
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "shared-memory",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    backend.run(job, &CancellationToken::new()).await.unwrap();
    let state = state.lock().unwrap();
    let pod = &state.submitted[0]["spec"]["template"]["spec"];
    assert!(
        pod["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|volume| volume["emptyDir"]["medium"] == "Memory"
                && volume["emptyDir"]["sizeLimit"] == "1073741824")
    );
    assert!(
        pod["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|mount| mount["mountPath"] == "/dev/shm")
    );
}

#[tokio::test]
async fn requires_aggregate_caps() {
    let root = tempfile::tempdir().unwrap();
    let (backend, state) = backend(root.path()).await;
    std::fs::write(root.path().join("server/drop-resources"), "").unwrap();
    let mut spec = spec("debian:stable-slim", "true");
    spec.containers = ["debian:stable-slim", "with-entrypoint"]
        .into_iter()
        .enumerate()
        .map(|(index, image)| ContainerSpec {
            name: format!("part-{index}"),
            image: Some(Image {
                reference: image.into(),
                platform: None,
            }),
            arguments: vec!["true".into()],
            workdir: None,
            environment: BTreeMap::new(),
            after: Vec::new(),
            attempts: 1,
            replaces_entrypoint: true,
            service: false,
        })
        .collect();
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "uncapped",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = backend
        .run(job, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("PodLevelResources required"));
    assert!(state.lock().unwrap().submitted.is_empty());
    std::fs::remove_file(root.path().join("server/drop-resources")).unwrap();
    std::fs::write(root.path().join("server/drop-created-resources"), "").unwrap();
    let job = Job {
        name: "dropped-cap",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = backend
        .run(job, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("admission changed"));
    let state = state.lock().unwrap();
    assert!(state.jobs["uwe-dropped-cap"].deleted);
    assert_eq!(state.jobs["uwe-dropped-cap"].process, 0);
    assert!(!state.calls.iter().any(|call| call.starts_with("PATCH")));
}

/// A daemon with a staging root removes its objects and its journal once it stopped.
#[tokio::test]
async fn daemons_clean_staging() {
    let root = tempfile::tempdir().expect("a folder");
    let backend = staged_backend(root.path()).await;
    let mut spec = spec("debian:stable-slim", "sleep 30");
    spec.outputs.clear();
    let daemon = EnvironmentValue::Literal("{}".into());
    (spec.environment).insert(executor::daemon::DAEMON_ENV.into(), daemon);
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-D-3-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let cancel = CancellationToken::new();
    let served = backend.run(job, &cancel).await.expect("a ready daemon");
    let journal = std::fs::read(served.root.join("remote.json")).expect("a journal");
    let journal: Value = serde_json::from_slice(&journal).expect("JSON");
    let plan = journal["staging"]["plan"]
        .as_str()
        .expect("a plan")
        .to_owned();
    let objects = &backend.remote.as_ref().expect("the staging").stage.objects;
    assert_eq!(objects.objects(&plan).await.unwrap().len(), 1);
    cancel.cancel();
    let released = tokio::time::timeout(Duration::from_secs(30), backend.release()).await;
    released.expect("the daemon stops");
    let left = objects.objects(&plan).await.expect("the plan");
    assert!(left.is_empty(), "{left:?}");
    assert!(!served.root.exists());
}

/// Recovery collects a completed capture even when its coordinator never observed completion.
#[tokio::test]
async fn recovers_unobserved_outputs() {
    let root = tempfile::tempdir().unwrap();
    let backend = staged_backend(root.path()).await;
    let trigger = root.path().join("finish-task");
    let spec = spec(
        "debian:stable-slim",
        &format!(
            "while [ ! -f {} ]; do sleep 0.01; done; echo recovered > out.txt",
            quote(&trigger.to_string_lossy()),
        ),
    );
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "crashed",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let attempt = backend.scratch.join("crashed");
    let journal = attempt.join("remote.json");
    let cancel = CancellationToken::new();
    let mut running = Box::pin(backend.run(job, &cancel));
    tokio::select! {
        result = &mut running => panic!("{result:?}"),
        () = until(|| accepted(&journal)) => {}
    }
    let record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    assert_eq!(record["collect"], true);
    let prefix = root
        .path()
        .join("staging")
        .join(record["staging"]["prefix"].as_str().unwrap());
    std::fs::write(&trigger, "").unwrap();
    // The coordinator is no longer polled while the pod completes its capture.
    until(|| {
        prefix.join("control/objects").exists()
            && root.path().join("server/uwe-crashed.exit.0").exists()
    })
    .await;
    drop(running);
    let exit = prefix.join("control/exit");
    let saved = root.path().join("saved-exit");
    std::fs::rename(&exit, &saved).unwrap();
    backend.reconcile().await.unwrap();
    assert!(journal.exists());
    assert!(prefix.join("files/1").exists());
    let independent = self::spec("debian:stable-slim", "echo independent > out.txt");
    let next = Job {
        name: "independent",
        spec: &independent,
        ..job
    };
    let result = backend.run(next, &CancellationToken::new()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(result.local_path("out.txt")).unwrap(),
        "independent\n"
    );
    assert!(journal.exists());
    assert!(prefix.join("files/1").exists());
    std::fs::rename(saved, exit).unwrap();
    backend.reconcile().await.unwrap();
    assert!(!journal.exists());
    assert_eq!(
        std::fs::read_to_string(attempt.join("work/out.txt")).unwrap(),
        "recovered\n"
    );
    assert!(!prefix.join("files/1").exists());
}

/// Results that cannot be collected stay in the staging root, as they have no other copy.
#[tokio::test]
async fn keeps_uncollected_results() {
    let root = tempfile::tempdir().expect("a folder");
    let backend = staged_backend(root.path()).await;
    let attempts = root.path().join("staging/attempts");
    let broken = root.path().join("server/break-staging");
    std::fs::write(&broken, attempts.to_string_lossy().as_bytes()).expect("breaks the staging");
    let spec = spec("debian:stable-slim", "echo done > out.txt");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-K-1-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = backend
        .run(job, &CancellationToken::new())
        .await
        .unwrap_err();
    set_modes(&attempts, 0o644);
    assert!(
        error.to_string().contains("object staging failed"),
        "{error}"
    );
    let objects = &backend.remote.as_ref().expect("the staging").stage.objects;
    let left = objects.objects("attempts/").await.expect("the attempts");
    assert!(!left.is_empty(), "the results are gone");
    let attempt = backend.scratch.join("run-K-1-1");
    assert!(attempt.join("remote.json").exists());
    backend.reconcile().await.unwrap();
    assert!(!attempt.join("remote.json").exists());
    assert_eq!(
        std::fs::read_to_string(attempt.join("work/out.txt")).unwrap(),
        "done\n"
    );
}

/// A stage-in failure keeps its diagnostic and retains an unavailable capture obligation.
#[tokio::test]
async fn reports_stage_failures() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, _) = backend(root.path()).await;
    let helper = root.path().join("server/helper");
    let script = "#!/bin/sh\necho 'uwe: cannot download the plan: refused' >&2\nexit 1\n";
    std::fs::write(&helper, script).expect("writes the helper");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&helper, mode).expect("runs");
    let objects = content_store::Store::local(&root.path().join("staging")).expect("a store");
    backend.remote = Some(PodStaging {
        stage: RemoteStage {
            objects,
            expiry: Duration::from_secs(600),
            max_outputs: 1,
            credentials: false,
            cleanup: true,
            multipart: None,
        },
        via: Via::Helper(Helper {
            image: "uwe-helper:test".into(),
            image_volume: true,
            secret: None,
            binary: None,
        }),
    });
    let spec = spec("debian:stable-slim", "true");
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "run-P-9-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = (backend.run(job, &CancellationToken::new()).await).expect_err("a failure");
    let text = error.to_string();
    assert!(
        text.contains("init container stage-in failed (exit code 1"),
        "{text}"
    );
    assert!(text.contains("cannot download the plan: refused"), "{text}");
    let stage = &backend.remote.as_ref().expect("the staging").stage;
    let contents = (stage.objects.objects("cas/").await).expect("the contents");
    assert_eq!(contents.len(), 2, "{contents:?}");
    assert!(backend.scratch.join("run-P-9-1/remote.json").exists());
}

/// Runs the staging helper when a pod of `stages_through_objects` starts this program as it.
#[test]
fn stage_helper() {
    if let Ok(arguments) = std::env::var("UWE_TEST_STAGE") {
        let arguments: Vec<String> = arguments.split('\u{1f}').map(str::to_owned).collect();
        // The first argument is `__stage`, as the uwe program takes it.
        executor::helper::main(&arguments[1..]).expect("the helper stages");
    }
}

/// Runs a task whose kubedal volume places its inputs and uploads its outputs after the pod.
#[tokio::test]
async fn stages_through_kubedal() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, state) = backend(root.path()).await;
    let data = root.path().join("staging");
    let objects = content_store::Store::local(&data).expect("a store");
    std::fs::write(
        root.path().join("server/data-node"),
        data.to_string_lossy().as_bytes(),
    )
    .expect("names the DataNode");
    backend.remote = Some(PodStaging {
        stage: RemoteStage {
            objects,
            expiry: Duration::from_secs(600),
            max_outputs: 4,
            credentials: false,
            cleanup: false,
            multipart: None,
        },
        via: Via::Kubedal(Kubedal {
            driver: "kubedal.arunaengine.org".into(),
            data_node: "staging".into(),
            namespace: Some("data".into()),
            upload: Duration::from_secs(60),
            helper: None,
            promote: false,
        }),
    });
    let source = root.path().join("source/in.txt");
    std::fs::create_dir_all(source.parent().expect("a folder")).expect("makes the folder");
    std::fs::write(&source, "hello\n").expect("writes the input");
    let staging = Staging {
        inputs: vec![Staged {
            path: "in.txt".into(),
            source,
            ..Default::default()
        }],
        ..Staging::default()
    };
    let spec = spec(
        "debian:stable-slim",
        "tr a-z A-Z < in.txt > out.txt && mkdir -p out && echo deep > out/deep.txt",
    );
    let spec = TaskSpec {
        outputs: ["out.txt", "out"]
            .map(|pattern| OutputRule {
                pattern: pattern.into(),
            })
            .to_vec(),
        ..spec
    };
    let placement = placement();
    let job = Job {
        name: "run-P-1-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let output = std::fs::read_to_string(finished.local_path("out.txt")).expect("an output");
    assert_eq!(output, "HELLO\n");
    let deep = std::fs::read_to_string(finished.local_path("out/deep.txt")).expect("an output");
    assert_eq!(deep, "deep\n");
    let submitted = state.lock().expect("the state").submitted[0].clone();
    let pod = &submitted["spec"]["template"]["spec"];
    assert!(pod.get("initContainers").is_none(), "{pod}");
    assert_eq!(
        pod["securityContext"]["fsGroup"],
        pod["containers"][0]["securityContext"]["runAsGroup"]
    );
    let csi = &pod["volumes"][0]["csi"];
    assert_eq!(csi["driver"], "kubedal.arunaengine.org");
    assert_eq!(csi["volumeAttributes"]["dataNode"], "staging");
    assert_eq!(csi["volumeAttributes"]["dataNodeNamespace"], "data");
    let list = csi["volumeAttributes"]["manifest"]
        .as_str()
        .expect("a file list");
    let list: Value =
        serde_json::from_slice(&std::fs::read(data.join(list)).expect("the list")).expect("a list");
    assert_eq!(list["version"], 1);
    assert_eq!(list["upload"]["path"], "upload");
    assert_eq!(list["upload"]["dataNodeNamespace"], "data");
    let paths: Vec<&str> = (list["files"].as_array().expect("files").iter())
        .map(|file| file["path"].as_str().unwrap_or_default())
        .collect();
    assert!(paths.contains(&"work/in.txt") && paths.contains(&"control/wrapper.sh"));
}

/// Version 2 of the kubedal manifest names inputs that kubedal reads where they lie, and asks
/// kubedal to put the outputs into the store, whose receipts come back with the attempt.
#[tokio::test]
async fn stages_kubedal_sources() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, state) = backend(root.path()).await;
    let data = root.path().join("staging");
    let objects = content_store::Store::local(&data).expect("a store");
    std::fs::write(
        root.path().join("server/data-node"),
        data.to_string_lossy().as_bytes(),
    )
    .expect("names the DataNode");
    backend.remote = Some(PodStaging {
        stage: RemoteStage {
            objects,
            expiry: Duration::from_secs(600),
            max_outputs: 4,
            credentials: false,
            cleanup: false,
            multipart: None,
        },
        via: Via::Kubedal(Kubedal {
            driver: "kubedal.arunaengine.org".into(),
            data_node: "staging".into(),
            namespace: None,
            upload: Duration::from_secs(60),
            helper: None,
            promote: true,
        }),
    });
    assert!(backend.direct_sources());
    let remote = root.path().join("dataproxy/reads.fq");
    std::fs::create_dir_all(remote.parent().expect("a folder")).expect("makes the folder");
    std::fs::write(&remote, "acgt\n").expect("writes the object");
    let mut parameters = BTreeMap::new();
    parameters.insert("recipient".to_owned(), "key-1".to_owned());
    let staging = Staging {
        direct: vec![executor::DirectSource {
            path: "reads.fq".into(),
            source: "aruna://object/01HOBJECT".into(),
            endpoints: vec!["dataproxy.example.org".into()],
            digest: task_model::Digest::sha256(b"acgt\n"),
            size: 5,
            executable: false,
            reference: storage::DirectRef {
                url: format!("file://{}", remote.display()),
                headers: Vec::new(),
                aruna_id: Some("01HOBJECT".into()),
                endpoint: Some("dataproxy.example.org".into()),
                encryption: Some(storage::Encryption {
                    scheme: "crypt4gh".into(),
                    parameters,
                }),
            },
        }],
        ..Staging::default()
    };
    let spec = spec("debian:stable-slim", "tr a-z A-Z < reads.fq > out.txt");
    let placement = placement();
    let job = Job {
        name: "run-P-1-1",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
    assert_eq!(finished.exit_code, Some(0));
    let receipt = finished.receipt("out.txt").expect("a receipt");
    assert_eq!(receipt.digest, task_model::Digest::sha256(b"ACGT\n"));
    assert_eq!(
        (receipt.size, receipt.location.as_str()),
        (5, "aruna://promoted/out.txt")
    );
    let submitted = state.lock().expect("the state").submitted[0].clone();
    let csi = &submitted["spec"]["template"]["spec"]["volumes"][0]["csi"];
    let location = csi["volumeAttributes"]["manifest"]
        .as_str()
        .expect("a file list");
    let list: Value =
        serde_json::from_slice(&std::fs::read(data.join(location)).expect("the list"))
            .expect("a list");
    assert_eq!(list["version"], 2);
    let source = &list["sources"][0];
    assert_eq!(source["path"], "work/reads.fq");
    assert_eq!(
        source["digest"],
        task_model::Digest::sha256(b"acgt\n").as_str()
    );
    assert_eq!(source["aruna_id"], "01HOBJECT");
    assert_eq!(source["endpoint"], "dataproxy.example.org");
    assert_eq!(source["encryption"]["scheme"], "crypt4gh");
    assert_eq!(source["encryption"]["parameters"]["recipient"], "key-1");
    assert_eq!(list["promote"]["receipts"], "control/receipts");
    assert!(
        list["promote"]["store"]
            .as_str()
            .is_some_and(|store| store.ends_with('/'))
    );
}

#[tokio::test]
async fn kubedal_discovers_outputs() {
    let root = tempfile::tempdir().unwrap();
    let (mut backend, state) = staged_state(root.path()).await;
    let data = root.path().join("staging");
    std::fs::write(
        root.path().join("server/data-node"),
        data.to_string_lossy().as_bytes(),
    )
    .unwrap();
    let file = root.path().join("server/helper");
    let binary = Binary {
        digest: task_model::Digest::sha256(&std::fs::read(&file).unwrap()),
        file,
        machine: Machine::Amd64,
        uploaded: Default::default(),
    };
    let remote = backend.remote.as_mut().unwrap();
    remote.stage.cleanup = false;
    remote.via = Via::Kubedal(Kubedal {
        driver: "kubedal.arunaengine.org".into(),
        data_node: "staging".into(),
        namespace: None,
        upload: Duration::from_secs(60),
        helper: None,
        promote: false,
    });
    let mut spec = spec(
        "debian:stable-slim",
        r#"echo chosen > selected.txt; echo discarded > discarded.txt
printf '%s' '{"out":{"class":"File","location":"selected.txt"}}' > cwl.output.json"#,
    );
    spec.output_manifest = Some("cwl.output.json".into());
    spec.outputs = vec![OutputRule {
        pattern: "cwl.output.json".into(),
    }];
    let (staging, placement) = (Staging::default(), placement());
    let job = Job {
        name: "missing-helper",
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let error = backend
        .run(job, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("configured helper_image or helper_file")
    );
    assert!(state.lock().unwrap().submitted.is_empty());
    if let Via::Kubedal(kubedal) = &mut backend.remote.as_mut().unwrap().via {
        kubedal.helper = Some(Helper {
            image: "uwe-helper:test".into(),
            image_volume: false,
            secret: None,
            binary: Some(binary),
        });
    }
    let job = Job {
        name: "json-kubedal",
        ..job
    };
    let result = backend.run(job, &CancellationToken::new()).await.unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(
        std::fs::read_to_string(result.local_path("selected.txt")).unwrap(),
        "chosen\n"
    );
    assert!(!result.local_path("discarded.txt").exists());
    assert!(result.files.iter().any(|file| file.path == "selected.txt"));
    let prefix = executor::capture::attempt_prefix(job).unwrap();
    let control = data.join(prefix).join("control");
    assert_eq!(
        std::fs::read_to_string(control.join("exit")).unwrap(),
        "0\n"
    );
    let index = std::fs::read_to_string(control.join("objects")).unwrap();
    assert_eq!(index.lines().count(), 2);
    assert!(index.contains("cwl.output.json"));
    assert!(index.contains("selected.txt"));
    assert!(!index.contains("discarded.txt"));
    let state = state.lock().unwrap();
    let pod = &state.submitted[0]["spec"]["template"]["spec"];
    assert!(pod.get("initContainers").is_none());
    let list = pod["volumes"][0]["csi"]["volumeAttributes"]["manifest"]
        .as_str()
        .unwrap();
    let list: Value = serde_json::from_slice(&std::fs::read(data.join(list)).unwrap()).unwrap();
    assert!(
        list["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| { file["path"] == "control/discover" && file["executable"] == true })
    );
}

/// The calls that a fake got, each as `METHOD path` with its body.
type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// A fake of the REST API of the Common Workflow Scheduler: it answers each call with 200 and
/// keeps it.
fn workflow_scheduler() -> (String, Calls) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = format!("http://{}/", listener.local_addr().expect("an address"));
    let shared = calls.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if let Some((method, path, _, body)) = request(&mut stream) {
                let body = serde_json::from_str(&body).unwrap_or(Value::Null);
                shared
                    .lock()
                    .expect("the calls")
                    .push((format!("{method} {path}"), body));
            }
            reply(&mut stream, "200 OK", "application/json", "{}");
        }
    });
    (address, calls)
}

/// Two tasks of a run with CWS: CWS learns of the run, the process and each task by the name
/// of its pod, and the pods name CWS as their scheduler.
#[tokio::test]
async fn schedules_with_cws() {
    let root = tempfile::tempdir().expect("a folder");
    let (mut backend, state) = backend(root.path()).await;
    let (address, calls) = workflow_scheduler();
    let mut settings = kubernetes_executor::cws::Settings::new(&address);
    settings.strategy = "rank_max-fair".into();
    let scheduler = json!({"schedulerName": settings.scheduler_name});
    backend.pod.add(&scheduler).expect("a pod option");
    backend.cws = Some(kubernetes_executor::cws::Client::new(settings, "run"));
    let source = root.path().join("in.txt");
    std::fs::write(&source, "hello\n").expect("writes the input");
    let staging = Staging {
        inputs: vec![Staged {
            path: "in.txt".into(),
            source,
            ..Default::default()
        }],
        ..Staging::default()
    };
    let placement = placement();
    let spec = spec("debian:stable-slim", "tr a-z A-Z < in.txt > out.txt");
    for name in ["run-UPPER-1-1", "run-UPPER-2-2"] {
        let job = Job {
            name,
            spec: &spec,
            staging: &staging,
            placement: &placement,
        };
        let finished = (backend.run(job, &CancellationToken::new()).await).expect("the job ends");
        assert_eq!(finished.exit_code, Some(0));
    }
    let calls = calls.lock().expect("the calls").clone();
    let paths: Vec<&str> = calls.iter().map(|(path, _)| path.as_str()).collect();
    let expected = [
        "POST /v1/scheduler/run",
        "POST /v1/scheduler/run/DAG/vertices",
        "POST /v1/scheduler/run/task/1",
        "POST /v1/scheduler/run/task/2",
    ];
    assert_eq!(paths, expected);
    let register = json!({"dns": address.trim_end_matches('/'), "namespace": NAMESPACE,
                          "strategy": "rank_max-fair"});
    assert_eq!(calls[0].1, register);
    assert_eq!(
        calls[1].1,
        json!([{"label": "UPPER", "type": "PROCESS", "uid": 1}])
    );
    let task = &calls[3].1;
    assert_eq!(
        task["runName"],
        format!("{}-pod", job_name("run-UPPER-2-2"))
    );
    assert_eq!(task["task"], "UPPER");
    assert_eq!(task["name"], "UPPER (2)");
    assert_eq!(task["repetition"], 1);
    assert_eq!(task["inputSize"], 6);
    assert_eq!(task["memoryInBytes"], 256 << 20);
    let submitted = state.lock().expect("the state").submitted.clone();
    assert_eq!(submitted.len(), 2);
    for job in &submitted {
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["schedulerName"], "workflow-scheduler");
    }
}

#[tokio::test]
async fn stops_left_jobs() {
    use executor::orphans::Outcome;
    let root = tempfile::tempdir().unwrap();
    let (mut backend, state) = backend(root.path()).await;
    backend.run = "run1".into();
    let mut other = KubernetesBackend::new(backend.cluster.clone(), backend.scratch.clone());
    other.configs =
        ImageConfigs::known([("debian:stable-slim".to_owned(), ImageConfig::default())]);
    other.run = "run1-b".into();
    // Three attempts start together, and their processes stop once the cluster took them.
    let spec = spec("debian:stable-slim", "sleep 30");
    let (staging, placement, cancel) = (Staging::default(), placement(), CancellationToken::new());
    let job = |name| Job {
        name,
        spec: &spec,
        staging: &staging,
        placement: &placement,
    };
    let (left, live, foreign) = ["run1-sort-1-1", "run1-live-1-1", "run1-b-sort-1-1"]
        .map(|name| backend.scratch.join(name))
        .into();
    tokio::select! {
        results = async { tokio::join!(
            backend.run(job("run1-sort-1-1"), &cancel),
            backend.run(job("run1-live-1-1"), &cancel),
            other.run(job("run1-b-sort-1-1"), &cancel),
        ) } => panic!("{results:?}"),
        () = until(|| [&left, &live, &foreign].iter().all(|root| accepted(&root.join("remote.json")))) => {}
    }
    // An attempt whose process still runs holds the lock of its journal.
    let lock = std::fs::File::options()
        .write(true)
        .open(live.join("remote.lock"))
        .unwrap();
    lock.lock().unwrap();
    // A journal from before the journals named their run.
    let old = backend.scratch.join("run1-old-1-1");
    std::fs::create_dir_all(&old).unwrap();
    let mut record: Value =
        serde_json::from_slice(&std::fs::read(left.join("remote.json")).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("run");
    std::fs::write(old.join("remote.json"), record.to_string()).unwrap();
    let submitted = state.lock().unwrap().submitted.clone();
    let run = |name: &str| {
        let job = submitted.iter().find(|job| job["metadata"]["name"] == name);
        job.unwrap()["metadata"]["annotations"]["uwe.dev/run"].clone()
    };
    assert_eq!(run("uwe-run1-sort-1-1"), "run1");
    assert_eq!(run("uwe-run1-b-sort-1-1"), "run1-b");

    let outcomes = |found: &[executor::orphans::Orphan]| -> Vec<(String, Outcome)> {
        (found.iter())
            .map(|orphan| (orphan.attempt.clone(), orphan.outcome.clone()))
            .collect()
    };
    let unclear = Outcome::Unclear("the journal names no run, so it may belong to another".into());
    let report = backend.report_run("run1").await.unwrap();
    assert_eq!(
        outcomes(&report),
        [
            ("run1-live-1-1".into(), Outcome::Running),
            ("run1-old-1-1".into(), unclear),
            ("run1-sort-1-1".into(), Outcome::Running),
        ]
    );
    assert_eq!(report[2].id.as_deref(), Some("uwe-run1-sort-1-1"));
    assert!(state.lock().unwrap().jobs.values().all(|job| !job.deleted));

    // A client of another identity may not stop them.
    let file = kube::config::Kubeconfig::read_from(root.path().join("kubeconfig")).unwrap();
    let options = kube::config::KubeConfigOptions::default();
    let config = kube::Config::from_custom_kubeconfig(file, &options).await;
    let client = kube::Client::try_from(config.unwrap()).unwrap();
    let mut stranger = KubernetesBackend::new(
        Cluster::new(client, NAMESPACE.into(), backend.cluster.server().into()),
        backend.scratch.clone(),
    );
    stranger.run = "run1".into();
    let refused = stranger.stop_run("run1").await.unwrap();
    assert!(
        refused
            .iter()
            .all(|orphan| matches!(orphan.outcome, Outcome::Kept(_)))
    );
    assert!(state.lock().unwrap().jobs.values().all(|job| !job.deleted));

    let stopped = backend.stop_run("run1").await.unwrap();
    let kept = |reason: &str| Outcome::Kept(reason.into());
    let expected = [
        (
            "run1-live-1-1".to_owned(),
            kept("the uwe process of the attempt still runs"),
        ),
        (
            "run1-old-1-1".into(),
            kept("the journal names no run, so it may belong to another"),
        ),
        ("run1-sort-1-1".into(), Outcome::Canceled),
    ];
    assert_eq!(outcomes(&stopped), expected);
    assert!(!left.join("remote.json").exists());
    {
        let state = state.lock().unwrap();
        assert!(state.jobs["uwe-run1-sort-1-1"].deleted);
        assert!(!state.jobs["uwe-run1-live-1-1"].deleted);
        assert!(!state.jobs["uwe-run1-b-sort-1-1"].deleted);
    }
    assert!(foreign.join("remote.json").exists());
    // A second call finds no journal of the stopped Job, so it asks nothing about it.
    let calls = state.lock().unwrap().calls.len();
    let again = backend.stop_run("run1").await.unwrap();
    assert_eq!(outcomes(&again), expected[..2]);
    assert_eq!(state.lock().unwrap().calls.len(), calls);
    lock.unlock().unwrap();
    let rest: Vec<_> = (state.lock().unwrap().jobs.values())
        .filter(|job| !job.deleted)
        .map(|job| job.process)
        .collect();
    for process in rest {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", "--", &format!("-{process}")])
            .status();
    }
}
