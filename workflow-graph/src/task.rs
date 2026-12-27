//! A concrete task that a driver asks for, and what came of it.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// The workflow language a driver runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Nextflow,
    Snakemake,
    Cwl,
    Argo,
    Wdl,
    /// A wir document, the workflow intermediate representation of uwe.
    Wir,
    /// A Galaxy tool XML file or a Galaxy workflow (`.ga`).
    Galaxy,
}

impl std::fmt::Display for Language {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Language::Nextflow => "nextflow",
            Language::Snakemake => "snakemake",
            Language::Cwl => "cwl",
            Language::Argo => "argo",
            Language::Wdl => "wdl",
            Language::Wir => "wir",
            Language::Galaxy => "galaxy",
        })
    }
}

/// Identifies a task inside one run. Drivers choose the numbers; they must be unique per run.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct TaskId(pub u64);

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One execution in a container: what a TES task holds, plus where the task comes from.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    /// For logs, like `NFCORE_DEMO:DEMO:FASTQC (SAMPLE1)` or `bwa_map (sample=A)`.
    pub name: String,
    /// The process, rule, step or template the task is an instance of.
    pub step: String,
    /// The container image; `None` when the workflow names none.
    pub image: Option<String>,
    /// The program and its arguments, like `["bash", "-ue", ".command.sh"]`.
    pub command: Vec<String>,
    /// The shell script of the task as the workflow wrote it, when there is one. The command
    /// runs it, possibly with code of the driver around it, like Nextflow's capture of `env`
    /// outputs. The simulator reads it to find the files the task makes.
    pub script: Option<String>,
    /// The working directory inside the container; `None` for the executor's default.
    pub workdir: Option<String>,
    pub environment: BTreeMap<String, String>,
    pub inputs: Vec<Input>,
    /// Output paths or shell globs, relative to the working directory unless absolute.
    pub outputs: Vec<String>,
    /// Optional JSON manifest naming additional File and Directory outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_manifest: Option<String>,
    /// Text for standard input, when the task reads one.
    pub stdin: Option<String>,
    /// Keep successful streams as locations without loading their text; consumers read them
    /// through `Files` when needed. Leave false for stdout-driven outputs and expressions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defer_logs: bool,
    pub resources: Resources,
    /// Whether the workflow lets the task use the network: CWL tools run without it unless
    /// they ask for it with `NetworkAccess`; the other languages do not say, and the run
    /// decides. Executors that can cut a container off the network do so.
    #[serde(default, skip_serializing_if = "Network::is_unstated")]
    pub network: Network,
    /// Tasks this one must wait for besides those that made its input files, like Argo steps
    /// or Snakemake rules ordered without files. Each must be a task that the driver asked for
    /// before this one; the engine starts this task only when all of them have finished.
    pub after: Vec<TaskId>,
    /// Containers share task files; the first owns stdin, stdout and output collection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<Container>,
    /// Whether `command` replaces the entrypoint of the image, as the `command` of a container
    /// of Kubernetes does, instead of running through it, as the arguments of `docker run` do.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replaces_entrypoint: bool,
    /// Whether a stored result of an earlier run may answer the task. A CWL tool with
    /// `WorkReuse` and `enableReuse: false` runs every time; its result is still stored.
    #[serde(default, skip_serializing_if = "Reuse::is_allowed")]
    pub reuse: Reuse,
    /// Selects Kubernetes image or explicit identity and starting directory; `None` uses the
    /// uwe user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as: Option<RunAs>,
    /// The site that must run the task, like the `place` of a wir op; a run without that
    /// site refuses the task. `None` lets the run choose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Exit codes besides 0 that the workflow takes as a success, so that the executor keeps
    /// the outputs, like `successCodes` of CWL and `returnCodes` of WDL.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub success_codes: BTreeSet<i32>,
    /// Whether 0 fails the task, as with `returnCodes: 1` of WDL. Older records do not say it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zero_fails: bool,
    /// Where volumes lie in the container, like a ConfigMap of Argo whose files are inputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<String>,
    /// Digest of non-staged inputs, like Nextflow `val` inputs, that enter the task key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_digest: Option<String>,
}

/// The user and group that a container runs as, like `runAsUser` and `runAsGroup` of a
/// Kubernetes `securityContext`; `None` keeps what the image says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<u32>,
}

/// One container of a task that runs several.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    /// Unique in the task, and a safe file name.
    pub name: String,
    pub image: Option<String>,
    /// The program and its arguments; an empty list runs the image's default command.
    pub command: Vec<String>,
    /// Where the container starts; `None` for the work directory of the task.
    pub workdir: Option<String>,
    pub environment: BTreeMap<String, String>,
    /// The containers of the task, by name, that must end with exit code 0 before this one
    /// starts. When one of them fails, this one does not run and fails too.
    pub after: Vec<String>,
    /// How often the container runs its command at most while it fails, at least once, like
    /// the `retryStrategy` of an Argo container set.
    pub attempts: u32,
    /// Whether `command` replaces the entrypoint of the image, as for the task.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replaces_entrypoint: bool,
    /// Whether the container serves the others beside them and stops once they ended, like
    /// an Argo sidecar; its exit code does not count.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub service: bool,
}

/// Whether a workflow lets a task use the network.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    /// The workflow does not say; the run decides, and gives the network unless told not to.
    #[default]
    Unstated,
    /// The workflow lets the task use the network, like a CWL tool with `NetworkAccess`.
    Allowed,
    /// The task runs without network, like a CWL tool without `NetworkAccess`.
    Denied,
}

/// Whether a stored result may answer a task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reuse {
    /// A stored result answers the task when the run allows it.
    #[default]
    Allowed,
    /// The task runs every time, like a CWL tool with `enableReuse: false`.
    Denied,
    /// The task neither reads nor writes cached results, like Nextflow's `cache false`.
    Disabled,
    /// Only a result of the run that is resumed answers the task, never one of another run,
    /// like a wir op with `cache: resume`.
    Lineage,
}

impl Reuse {
    fn is_allowed(&self) -> bool {
        *self == Reuse::Allowed
    }
}

impl Network {
    fn is_unstated(&self) -> bool {
        *self == Network::Unstated
    }
}

impl Task {
    /// Whether the task does nothing: it has neither a command nor an image, like a CWL
    /// `Operation` or a Snakemake rule without an action.
    pub fn is_no_op(&self) -> bool {
        self.command.is_empty() && self.image.is_none()
    }
}

/// A file or directory the task reads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Input {
    /// Where the task sees it, relative to the working directory unless absolute.
    pub path: String,
    /// Where it comes from: a local path (possibly an output of an earlier task), or a URL
    /// like `https://`, `s3://` or `gs://`.
    pub source: String,
    pub directory: bool,
    /// Whether the workflow does not say if this is a file or a directory, like a `path` of
    /// Nextflow. Never serialized, so that the fingerprints of recorded tasks stay valid.
    #[serde(skip)]
    pub kind_unstated: bool,
    /// Literal content, for a file that the workflow writes itself, like a CWL
    /// `InitialWorkDir` entry or an Argo `raw` artifact.
    pub content: Option<String>,
    /// Whether and how the task may change the input.
    #[serde(default, skip_serializing_if = "Writable::is_no")]
    pub writable: Writable,
    /// Whether the task runs the file as a program, like the script of an Argo script
    /// template that its command runs directly: the task gets a copy that it may run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
}

impl Input {
    /// Why this input and `other` cannot share their path: they are not the same, so one would be
    /// lost.
    pub fn clash(&self, other: &Input) -> Option<String> {
        let shown = |input: &Input| match input.source.is_empty() {
            true => "one that the workflow writes".to_owned(),
            // The query of an address may hold a signature.
            false => crate::files::address_path(&input.source).to_owned(),
        };
        let same = self.source == other.source && self.content == other.content;
        (!same).then(|| {
            let (first, second, path) = (shown(self), shown(other), &self.path);
            format!("two different files, {first} and {second}, would both be staged as {path}")
        })
    }
}

/// Whether and how a task may change an input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Writable {
    /// The task only reads it; the default.
    #[default]
    No,
    /// The task gets a copy of its own, which it may change and no other task sees, as a CWL
    /// `InitialWorkDir` entry with `writable: true`.
    Copy,
    /// Changes a local input in place for later tasks; this task never reuses a cached result.
    InPlace,
    /// The task works in the folder where it is, like Snakemake's working directory. A stored
    /// result may answer it, by the path of the folder and the declared inputs in it, which
    /// are hashed where they are; the driver then puts the outputs back into the folder.
    Shared,
}

impl Writable {
    fn is_no(&self) -> bool {
        *self == Writable::No
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Resources {
    pub cpus: Option<f64>,
    pub memory_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
    pub time_seconds: Option<u64>,
    pub gpus: Option<u32>,
    /// The queue of the executor that runs the task, like Nextflow's `queue` directive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    /// Labels for the job of the task, like Nextflow's `resourceLabels`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Options of the executor for the task by name, like Nextflow's `pod` and `nomadOptions`,
    /// and the named options of `accelerator`, like its `type`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, serde_json::Value>,
}

/// What came of an attempt of a task.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub id: TaskId,
    /// Which attempt of the task this was, counting from 1; the engine sets it.
    pub attempt: u32,
    pub exit_code: i32,
    /// An executor failure, distinct from a program's exit status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskError>,
    /// Whether native output validation accepted this attempt. `None` is no recorded decision,
    /// including historical outcomes and attempts the driver did not hear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<bool>,
    /// The output files, by the path the driver asked for and the local path that holds them.
    pub files: Vec<OutputFile>,
    pub stdout: String,
    pub stderr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_log: Option<Stream>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_log: Option<Stream>,
    /// Whether an earlier result answered the task, so that it did not run.
    pub cached: bool,
    /// The image as the task ran in it, pinned to its digest where it has one; `None` when no
    /// container ran, as in a simulated run.
    pub image: Option<String>,
    /// When the attempt started and ended. The engine fills in what the executor leaves out.
    pub started: Option<SystemTime>,
    pub ended: Option<SystemTime>,
    /// What the attempt used, when the executor could measure it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Where other tasks reach a daemon task that is ready, like the IP of its pod.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The digest of each input, like `sha256:<hex>`, by the path the task sees it at, as the
    /// executor hashed it: a file, or the manifest of a directory. Empty when the executor
    /// does not hash inputs, as the simulator does not.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, String>,
    /// The paths of the inputs that are directories, also where the task does not say so.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub input_folders: BTreeSet<String>,
    /// The result of the reproducibility check, when the result came from the cache and the
    /// task ran again to see whether its tool gives the same bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reproducibility: Option<ReproducibilityCheck>,
    /// How the containers of a task that runs several ended, in the order of `Task.containers`,
    /// the main one first, whose streams are those of the outcome.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<ContainerOutcome>,
}

/// Why execution ended without a program exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskError {
    System,
    Transient,
    Cancelled,
}

/// How one container of a task that runs several ended.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerOutcome {
    pub name: String,
    /// Its exit code; `None` when it did not record one.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_log: Option<Stream>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_log: Option<Stream>,
}

/// Captured stream metadata for deferred reads and durable retention.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stream {
    pub location: String,
    pub digest: String,
    pub size: u64,
}

/// A task whose result came from the cache, run again to see whether its tool gives the same
/// bytes from the same inputs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReproducibilityCheck {
    /// The run that made the result in the cache.
    pub earlier_run: String,
    pub verdict: Verdict,
}

/// What the task gave when it ran again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// Every output has the same digest as in the cache.
    Same,
    /// These outputs, by path, have other digests than in the cache, or only one of the two
    /// results has them.
    Differs { paths: Vec<String> },
    /// The task failed this time, with this exit code.
    Failed { exit_code: i32 },
}

/// What an attempt of a task used, as the cgroup of its container counted it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// The CPU time, in microseconds.
    pub cpu_usec: Option<u64>,
    /// The peak of memory, in bytes, page cache included.
    pub memory_peak: Option<u64>,
    /// The bytes read from and written to block devices.
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    /// The largest memory and anonymous memory of the cgroup, sampled once per second while
    /// the task ran, the peak at the last sample, and the memory of the machine, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmem: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_vmem: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFile {
    /// The path relative to the working directory, as the task made it.
    pub path: String,
    /// Where the file is now: a path on this machine, or a URL like `s3://bucket/key` of a
    /// store elsewhere.
    pub location: String,
    pub directory: bool,
    /// The size of the file, or of all files in a directory, when the executor knows it.
    pub size: Option<u64>,
    /// The digest of the file, or of the manifest of a directory, like `sha256:<hex>`, when
    /// the executor knows it.
    pub digest: Option<String>,
}
