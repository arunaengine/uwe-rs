//! How the pods of a backend get their files when the nodes share no folders with this machine:
//! through the uwe helper and a plan, or through kubedal volumes.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;
use std::time::Duration;

use executor::capture::{RECORDS, capture};
use executor::process::Mount;
use executor::remote::RemoteStage;
use executor::wrapper::{Folders, quote, wrapper};
use executor::{CONTROL, ContainerRun, ExecutorError, HOME, Job};
use serde_json::{Value, json};
use task_model::TaskSpec;

use crate::manifest::{Helper, Volumes, stage};

/// The staging root of a backend, and how its pods reach it.
#[derive(Clone, Debug)]
pub struct PodStaging {
    pub stage: RemoteStage,
    pub via: Via,
}

/// How the pods reach the staging root.
#[derive(Clone, Debug)]
pub enum Via {
    /// The uwe helper, from an image that holds only the binary, with presigned requests.
    Helper(Helper),
    /// The kubedal CSI driver, which places the inputs and uploads the outputs after the pod.
    Kubedal(Kubedal),
}

/// The kubedal setup that the staging root needs.
#[derive(Clone, Debug)]
pub struct Kubedal {
    /// The name of the CSI driver, like `kubedal.arunaengine.org`.
    pub driver: String,
    /// The DataNode whose folder is the staging root.
    pub data_node: String,
    /// The namespace of the DataNode; `None` for the namespace of the Jobs.
    pub namespace: Option<String>,
    /// How long kubedal may take to upload the outputs after the pod ended.
    pub upload: Duration,
    /// An explicit helper source for discovering JSON-selected outputs before CSI upload.
    pub helper: Option<Helper>,
    /// Whether kubedal puts the outputs into the content store itself and gives receipts for
    /// them, which needs version 2 of its manifest.
    pub promote: bool,
}

/// What an attempt staged: where it sends its outputs back, and how its pod sees its folder.
#[derive(Debug)]
pub struct Prepared {
    pub prefix: String,
    /// What the container sees besides the folder of the attempt.
    pub mounts: Vec<Mount>,
    pub volumes: Volumes,
    /// Where the node reads the plan of the helper, or the file list of kubedal.
    location: String,
    /// The plan or the file list in the staging root, in `cas/`.
    pub plan: String,
    /// The group that kubedal gives the files of the volume, so that the task may change them.
    group: Option<u32>,
    /// Where the pod downloads the binary of [`crate::Helper::binary`].
    binary: Option<String>,
    discovery: bool,
}

/// The folder of the attempt that kubedal uploads to the attempt prefix.
const UPLOAD: &str = "upload";

impl PodStaging {
    /// Whether staging exposes reusable credentials to the workload container.
    pub fn credentials(&self) -> bool {
        matches!(&self.via, Via::Helper(helper) if self.stage.credentials || helper.secret.is_some())
    }

    /// Rejects an uploaded helper that cannot execute on the task's selected platform.
    pub fn platform(&self, platform: &str) -> Result<(), ExecutorError> {
        let helper = match &self.via {
            Via::Helper(helper) => Some(helper),
            Via::Kubedal(kubedal) => kubedal.helper.as_ref(),
        };
        if let Some(binary) = helper.and_then(|helper| helper.binary.as_ref())
            && (platform.split('/').next() != Some("linux")
                || platform.split('/').nth(1) != Some(binary.machine.kubernetes()))
        {
            return Err(ExecutorError::Unsupported(format!(
                "Kubernetes helper architecture {} does not match task platform {platform}",
                binary.machine.kubernetes(),
            )));
        }
        Ok(())
    }

    /// Uploads the inputs and the captured wrapper of `spec`, which runs as `run`.
    pub async fn prepare(
        &self,
        job: Job<'_>,
        run: &ContainerRun<'_>,
        spec: &TaskSpec,
        staging: &executor::Staging,
    ) -> Result<Prepared, ExecutorError> {
        let root = run.root;
        let discovery = executor::helper::Discovery::of(spec, staging);
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let (control, home) = (text(&root.join(CONTROL)), text(&root.join(HOME)));
        let (outbox, owner) = (text(&root.join("outbox")), run.access.owner());
        let folders = Folders {
            work: &run.inside(),
            control: &control,
            home: &home,
            outbox: &outbox,
            owner: &owner,
        };
        let script = wrapper(spec, &folders);
        let kubedal = match &self.via {
            Via::Helper(helper) => {
                let binary = match &helper.binary {
                    Some(binary) => Some(self.stage.binary(binary).await?),
                    None => None,
                };
                let transfer = text(&root.join(executor::helper::TRANSFER));
                let extra = [("control/wrapper.sh", capture(&script, &transfer)?)];
                // A task that runs as a user that the image names may differ from the helper.
                let open = spec.run_as.is_some_and(|run_as| run_as.user.is_none());
                let planned = self
                    .stage
                    .plan_discovery(job, root, &extra, &[], RECORDS, open, discovery, false)
                    .await?;
                return Ok(Prepared {
                    prefix: planned.prefix,
                    mounts: planned.mounts,
                    volumes: Volumes::Under {
                        root: root.to_owned(),
                        source: json!({"emptyDir": {}}),
                    },
                    location: planned.location,
                    plan: planned.plan,
                    group: None,
                    binary,
                    discovery: false,
                });
            }
            Via::Kubedal(kubedal) => kubedal,
        };
        let files = text(&root.join(UPLOAD).join("files"));
        let records = text(&root.join(UPLOAD).join(CONTROL));
        let helper = match &discovery {
            Some(_) => Some(kubedal.helper.as_ref().ok_or_else(|| {
                ExecutorError::Unsupported(
                    "kubedal JSON outputs require a configured helper_image or helper_file".into(),
                )
            })?),
            None => None,
        };
        let transfer = if discovery.is_some() {
            text(&root.join(executor::helper::TRANSFER))
        } else {
            files.clone()
        };
        let script = capture(&script, &transfer)?;
        let script = script
            .strip_suffix("exit \"$status\"\n")
            .expect("a final exit");
        let names: Vec<String> = RECORDS.iter().map(|name| quote(name)).collect();
        let discover = match &discovery {
            Some(discovery) => format!(
                "if [ \"$status\" -eq 0 ]; then\n    {} __stage discover {} {} || exit 125\n    \
                 rm -rf {} && mv {} {} || exit 125\nfi\n",
                quote(&text(&root.join(CONTROL).join("discover"))),
                quote(&text(root)),
                quote(&serde_json::to_string(discovery).map_err(failed)?),
                quote(&files),
                quote(&text(&root.join(executor::helper::TRANSFER))),
                quote(&files),
            ),
            None => String::new(),
        };
        let script = format!(
            "{script}{discover}mkdir -p {records}\nfor name in {}; do\n    [ ! -f \"$control/$name\" ] || \
             cp \"$control/$name\" {records}/\ndone\nexit \"$status\"\n",
            names.join(" "),
            records = quote(&records),
        );
        let prefix = executor::capture::attempt_prefix(job)?;
        let binary = helper.and_then(|helper| helper.binary.as_ref());
        let binaries: Vec<_> = binary
            .map(|binary| ("control/discover", binary.file.as_path()))
            .into_iter()
            .collect();
        let mut layout = (self.stage)
            .upload(job, root, &[("control/wrapper.sh", script)], &binaries)
            .await?;
        for file in &mut layout.files {
            if file.path == "control/discover" {
                file.executable = true;
            }
        }
        let mut directories = layout.directories;
        directories.push(UPLOAD.into());
        let files: Vec<Value> = (layout.files.iter())
            .map(|file| {
                json!({
                    "path": file.path,
                    "source": content_store::layout::content(&file.digest),
                    "sha256": file.digest.hex(),
                    "size": file.size,
                    "executable": file.executable,
                })
            })
            .collect();
        let mut upload = json!({"dataNode": kubedal.data_node, "prefix": prefix, "path": UPLOAD});
        let mut attributes = json!({"dataNode": kubedal.data_node});
        if let Some(namespace) = &kubedal.namespace {
            upload["dataNodeNamespace"] = json!(namespace);
            attributes["dataNodeNamespace"] = json!(namespace);
        }
        let mut list = json!({
            "version": 1,
            "files": files,
            "directories": directories,
            "upload": upload,
        });
        // Version 1 of kubedal reads only files of the staging root, so it refuses version 2.
        let sources: Vec<Value> = layout.direct.iter().map(source).collect();
        if !sources.is_empty() || kubedal.promote {
            list["version"] = json!(2);
            list["sources"] = json!(sources);
        }
        if kubedal.promote {
            list["promote"] = json!({
                "store": self.stage.objects.url(""),
                "content": "cas",
                "receipts": format!("{CONTROL}/{}", executor::RECEIPTS),
            });
        }
        let text = serde_json::to_vec(&list).map_err(failed)?;
        let digest = (self.stage.objects.put_content(text.into()).await).map_err(failed)?;
        let location = content_store::layout::content(&digest);
        attributes["manifest"] = json!(location);
        let plan = location.clone();
        let source = json!({"csi": {"driver": kubedal.driver, "volumeAttributes": attributes}});
        Ok(Prepared {
            prefix,
            mounts: layout.mounts,
            volumes: Volumes::Under {
                root: root.to_owned(),
                source,
            },
            location,
            plan,
            group: match run.access.run_as {
                None => Some(run.owner.1),
                Some(run_as) => run_as.group,
            },
            binary: None,
            discovery: discovery.is_some(),
        })
    }

    /// Adds to the Job what its pod needs for staging: the helper, or the group of kubedal. The
    /// task keeps its time, `seconds`.
    pub fn complete(
        &self,
        job: &mut Value,
        prepared: &Prepared,
        root: &Path,
        seconds: Option<u64>,
    ) {
        match &self.via {
            Via::Helper(helper) => {
                let (root, binary) = (root.to_string_lossy(), prepared.binary.as_deref());
                stage(job, helper, &root, &prepared.location, binary, seconds)
            }
            Via::Kubedal(kubedal) => {
                if let Some(group) = prepared.group {
                    job["spec"]["template"]["spec"]["securityContext"] = json!({"fsGroup": group});
                }
                if prepared.discovery
                    && let Some(binary) = kubedal
                        .helper
                        .as_ref()
                        .and_then(|helper| helper.binary.as_ref())
                {
                    job["spec"]["template"]["spec"]["nodeSelector"] = json!({
                        "kubernetes.io/os": "linux", "kubernetes.io/arch": binary.machine.kubernetes(),
                    });
                }
                if prepared.discovery
                    && let Some(helper) = &kubedal.helper
                    && helper.binary.is_none()
                {
                    let pod = &mut job["spec"]["template"]["spec"];
                    let mut resources = pod["containers"][0]["resources"].clone();
                    for kind in ["limits", "requests"] {
                        if let Some(resources) = resources[kind].as_object_mut() {
                            resources.remove("nvidia.com/gpu");
                        }
                    }
                    pod["initContainers"] = json!([{
                        "name": "discover", "image": helper.image,
                        "command": ["/uwe", "__stage", "install", root.join(CONTROL).join("discover")],
                        "resources": resources,
                        "securityContext": pod["containers"][0]["securityContext"],
                        "volumeMounts": [{"name": crate::manifest::FOLDERS, "mountPath": root}],
                    }]);
                }
            }
        }
    }

    /// How long the pod may take to go away: kubedal uploads the outputs on the way.
    pub fn grace(&self) -> Option<Duration> {
        match &self.via {
            Via::Helper(_) => None,
            Via::Kubedal(kubedal) => Some(kubedal.upload),
        }
    }

    /// Whether kubedal puts the outputs into the content store and writes their receipts.
    pub fn promotes(&self) -> bool {
        matches!(&self.via, Via::Kubedal(kubedal) if kubedal.promote)
    }

    /// Downloads what the attempt sent back into its folder `root`.
    pub async fn collect(&self, prepared: &Prepared, root: &Path) -> Result<(), ExecutorError> {
        self.stage.collect(&prepared.prefix, root, RECORDS).await
    }
}

/// The entry of version 2 of the kubedal manifest for an input that kubedal reads where it
/// lies, like the object of an Aruna DataProxy, instead of from the staging root.
fn source(file: &executor::DirectSource) -> Value {
    let reference = &file.reference;
    let mut source = json!({
        "path": file.path,
        "source_uri": reference.url,
        "digest": file.digest.as_str(),
        "sha256": file.digest.hex(),
        "size": file.size,
        "executable": file.executable,
    });
    if !reference.headers.is_empty() {
        let headers: serde_json::Map<String, Value> = (reference.headers.iter())
            .map(|(name, value)| (name.clone(), json!(value)))
            .collect();
        source["headers"] = Value::Object(headers);
    }
    if let Some(id) = &reference.aruna_id {
        source["aruna_id"] = json!(id);
    }
    if let Some(endpoint) = &reference.endpoint {
        source["endpoint"] = json!(endpoint);
    }
    if let Some(encryption) = &reference.encryption {
        source["encryption"] = json!({
            "scheme": encryption.scheme,
            "parameters": encryption.parameters,
        });
    }
    source
}

fn failed(error: impl std::fmt::Display) -> ExecutorError {
    std::io::Error::other(format!("kubedal staging failed: {error}")).into()
}
