//! The batch job of an attempt: the options of `sbatch`, and the job script that runs the
//! wrapper of the task in its container on a node.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};

use executor::containers::recording_its_end;
use executor::wrapper::quote;
use executor::{CONTROL, ContainerRun, EngineCommand, ExecutorError, Job};

/// The job script in the control folder of an attempt.
pub const SCRIPT: &str = "job.sh";
/// The file in the control folder that gets the output of the job, like the errors of the
/// container runtime.
pub const LOG: &str = "slurm.log";
/// The file in the control folder where the job records the exit code of the container once
/// it ended, so that the files of the task are complete.
pub const CONTAINER_EXIT: &str = "container-exit";
pub(crate) const ENGINE_EXIT: &str = "engine-exit";

pub(crate) fn engine_marker(root: &Path) -> PathBuf {
    root.with_file_name(format!(
        ".{}.{ENGINE_EXIT}",
        root.file_name().unwrap_or_default().to_string_lossy()
    ))
}

/// How the nodes run the containers of tasks.
#[derive(Clone, Debug)]
pub enum Container {
    /// Apptainer or Singularity, by its command. It runs images of registries as the user,
    /// inside the job, so that SLURM limits and stops it.
    Apptainer(String),
    /// Podman or Docker. The container may run outside the job, so it gets the limits of the
    /// job and stops with it.
    Engine(EngineCommand),
}

/// The options of `sbatch` for an attempt whose scratch directory is `root`, then the `extra`
/// options of the user, which win. The job may run `margin` seconds longer than its task, for
/// staging and the start of its container; the task itself keeps its time.
pub fn sbatch_options(job: Job<'_>, root: &Path, margin: u64, extra: &[String]) -> Vec<String> {
    let placement = job.placement;
    let mut options = head(job.name, root);
    options.push(format!("--cpus-per-task={}", placement.cpus.max(1)));
    if let Some(bytes) = placement.memory_bytes {
        options.push(format!("--mem={}M", bytes.div_ceil(1 << 20)));
    }
    if let Some(seconds) = placement.time_seconds {
        options.push(format!("--time={}", time(seconds.saturating_add(margin))));
    }
    let mut gpus = std::collections::BTreeMap::<Option<&str>, u64>::new();
    for gpu in placement.accelerators.iter().filter(|gpu| gpu.count > 0) {
        *gpus.entry(gpu.kind.as_deref()).or_default() += u64::from(gpu.count);
    }
    if !gpus.is_empty() {
        let types: Vec<_> = gpus
            .into_iter()
            .map(|(kind, count)| match kind {
                Some(kind) => format!("{kind}:{count}"),
                None => count.to_string(),
            })
            .collect();
        options.push(format!("--gpus={}", types.join(",")));
    }
    if let Some(queue) = &placement.queue {
        options.push(format!("--partition={queue}"));
    }
    options.extend(extra.iter().cloned());
    options
}

pub(crate) fn check_gpus(placement: &task_model::Placement) -> Result<(), ExecutorError> {
    for gpu in placement.accelerators.iter().filter(|gpu| gpu.count > 0) {
        if let Some(kind) = &gpu.kind
            && (kind.is_empty()
                || !kind
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                || ![
                    "nvidia", "tesla", "rtx", "a100", "a10", "a30", "a40", "h100", "h200", "v100",
                    "p100", "t4", "l4", "l40",
                ]
                .iter()
                .any(|prefix| kind.to_ascii_lowercase().starts_with(*prefix)))
        {
            return Err(ExecutorError::Unsupported(format!(
                "SLURM accelerator kind `{kind}` requires unsupported container integration"
            )));
        }
    }
    Ok(())
}

pub(crate) fn shared_memory(
    container: &Container,
    spec: &task_model::TaskSpec,
) -> Result<Option<u64>, ExecutorError> {
    let Some(task_model::EnvironmentValue::Literal(text)) =
        spec.environment.get("UWE_CONTAINER_FLAGS")
    else {
        return Ok(None);
    };
    let flags: std::collections::BTreeMap<String, i64> = serde_json::from_str(text)
        .map_err(|_| ExecutorError::Unsupported("invalid container launch flags".into()))?;
    let Some(bytes) = flags.get("shm").copied() else {
        return Ok(None);
    };
    let bytes = u64::try_from(bytes)
        .map_err(|_| ExecutorError::Unsupported("negative shared memory request".into()))?;
    if !matches!(container, Container::Engine(_)) {
        return Err(ExecutorError::Unsupported(
            "SLURM shared memory sizing requires Docker or Podman".into(),
        ));
    }
    Ok(Some(bytes))
}

pub(crate) fn size_memory(container: &Container, script: String, bytes: Option<u64>) -> String {
    let (Container::Engine(engine), Some(bytes)) = (container, bytes) else {
        return script;
    };
    let command = format!("{} 'run' '--init'", quote(&engine.program));
    script.replace(&command, &format!("{command} '--shm-size={bytes}'"))
}

/// Changes `options` for a cluster that gives each CPU a fixed memory and refuses memory
/// requests: no `--mem`, and enough CPUs for the memory at `gb` GB of 2^30 bytes per CPU.
pub fn per_cpu_memory(options: &mut Vec<String>, gb: f64) {
    let memory = (options.iter()).find_map(|option| {
        option
            .strip_prefix("--mem=")?
            .strip_suffix('M')?
            .parse::<u64>()
            .ok()
    });
    options.retain(|option| !option.starts_with("--mem="));
    let Some(memory) = memory else {
        return;
    };
    let needed = (memory as f64 / (gb * 1024.0)).ceil() as u32;
    for option in options.iter_mut() {
        let cpus = option
            .strip_prefix("--cpus-per-task=")
            .and_then(|cpus| cpus.parse().ok());
        if let Some(cpus) = cpus {
            *option = format!("--cpus-per-task={}", needed.max(cpus));
        }
    }
}

/// What the job that pulls an image into a SIF file asks for. Very large images may need more
/// than the default of 2 CPUs, 4 GB and one hour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PullResources {
    pub cpus: u32,
    pub memory_mb: u64,
    pub time_seconds: u64,
}

impl Default for PullResources {
    fn default() -> PullResources {
        PullResources {
            cpus: 2,
            memory_mb: 4096,
            time_seconds: 3600,
        }
    }
}

/// The options of `sbatch` for the job that pulls an image into a SIF file in `root`: the
/// resources of `pull`, then the `extra` options of the user.
pub fn pull_options(
    name: &str,
    root: &Path,
    pull: &PullResources,
    extra: &[String],
) -> Vec<String> {
    let mut options = head(name, root);
    options.extend([
        format!("--cpus-per-task={}", pull.cpus),
        format!("--mem={}M", pull.memory_mb),
        format!("--time={}", time(pull.time_seconds)),
    ]);
    options.extend(extra.iter().cloned());
    options
}

/// The options that every job of uwe gets: its name, its folder and its log.
fn head(name: &str, root: &Path) -> Vec<String> {
    vec![
        "--parsable".to_owned(),
        format!("--job-name=uwe-{name}"),
        format!("--chdir={}", root.display()),
        format!("--output={}", root.join(CONTROL).join(LOG).display()),
        "--nodes=1".into(),
        "--ntasks=1".into(),
    ]
}

/// A time in the form that SLURM reads, `days-hours:minutes:seconds`.
fn time(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (hours, rest) = (rest / 3600, rest % 3600);
    format!("{days}-{hours:02}:{:02}:{:02}", rest / 60, rest % 60)
}

/// The exit code that the job script records for a container that ran longer than the time of
/// its task, as `timeout` gives it.
pub const TIMED_OUT: i32 = 124;

/// How long a container that ran out of time may take to end after its stop signal.
const STOP_GRACE: u64 = 10;

/// Waits for the complete wrapper, runs the task container, syncs outputs and records its exit
/// code.
pub fn job_script(
    container: &Container,
    run: &ContainerRun<'_>,
    gpus: bool,
    time: Option<u64>,
    size: u64,
) -> String {
    let words: Vec<String> = (command(container, run, gpus).iter())
        .map(|word| quote(word))
        .collect();
    let control = run.root.join(CONTROL);
    let exit = quote(&control.join(CONTAINER_EXIT).to_string_lossy());
    let record = quote(&control.join(executor::wrapper::EXIT).to_string_lossy());
    format!(
        "#!/bin/bash\n# The uwe job of one attempt of a task.\n{}{}{}{}{}\nstatus=$?\n{}{}{}\
         [ \"$status\" -ne 0 ] || [ -s {record} ] || echo \"uwe: the container ended, but \
         the wrapper of the task recorded no exit code on $(hostname)\" >&2\n\
         echo $status > {exit}\n",
        wait_for(&[(PathBuf::from(run.script()), size)], &exit),
        engine_guard(
            container,
            &[run.name],
            &quote(&engine_marker(run.root).to_string_lossy()),
            ""
        ),
        clock(time),
        timeout(time),
        engine_launch(container, words.join(" "), 0),
        timed_out(time),
        engine_finish(container),
        durable(run.root)
    )
}

/// Runs image groups concurrently and records the first failure, preserving dependency exit
/// markers.
pub fn container_script(
    container: &Container,
    runs: &[ContainerRun<'_>],
    exits: &[Vec<PathBuf>],
    gpus: bool,
    time: Option<u64>,
    sizes: &[u64],
) -> String {
    let mut script = String::from("#!/bin/bash\n# The uwe job of one attempt of a task.\n");
    let exit = runs[0].root.join(CONTROL).join(CONTAINER_EXIT);
    let wrappers: Vec<(PathBuf, u64)> = (runs.iter().zip(sizes))
        .map(|(run, size)| (PathBuf::from(run.script()), *size))
        .collect();
    script.push_str(&wait_for(&wrappers, &quote(&exit.to_string_lossy())));
    let names: Vec<_> = runs.iter().map(|run| run.name).collect();
    let marker = engine_marker(runs[0].root);
    script.push_str(&engine_guard(
        container,
        &names,
        &quote(&marker.to_string_lossy()),
        "",
    ));
    script.push_str(clock(time));
    script.push_str("pids=\n");
    for (index, run) in runs.iter().enumerate() {
        let words: Vec<String> = (command(container, run, gpus).iter())
            .map(|word| quote(word))
            .collect();
        let exits: Vec<String> = (exits.get(index).into_iter().flatten())
            .map(|exit| exit.to_string_lossy().into_owned())
            .collect();
        let command = format!(
            "{}{}",
            timeout(time),
            engine_launch(container, words.join(" "), index)
        );
        script.push_str(&recording_its_end(&command, &exits));
        script.push_str("pids=\"$pids $!\"\n");
    }
    script.push_str(&format!(
        "status=0\nfor pid in $pids; do\n    wait \"$pid\"\n    code=$?\n    [ \"$status\" -ne 0 ] || status=$code\ndone\n{}{}{}echo \"$status\" > {}\n",
        timed_out(time),
        engine_finish(container),
        durable(runs[0].root),
        quote(&exit.to_string_lossy())
    ));
    script
}

pub(crate) fn engine_guard(
    container: &Container,
    _names: &[&str],
    marker: &str,
    publish: &str,
) -> String {
    let Container::Engine(engine) = container else {
        return String::new();
    };
    let engine = quote(&engine.program);
    let publish = if publish.is_empty() { ":" } else { publish };
    format!(
        "engine_done=\nengine_tag=$(cat /proc/sys/kernel/random/uuid) && \
         engine_dir=$(mktemp -d {marker}.XXXXXXXX) || exit {NOT_SEEN}\n\
         mark_engine() {{\n    echo \"$1\" > {marker} && sync -- {marker} && {publish}\n}}\n\
         engine_clean() {{\n    [ -z \"$engine_done\" ] || return 0\n    trap '' TERM INT HUP\n    failed=\n\
         owned=$(timeout --kill-after=5 10 {engine} ps --all --quiet --no-trunc \
         --filter \"label=org.uwe.invocation=$engine_tag\") || return 1\n\
         for id in $owned; do\n        recorded=\n        for file in \"$engine_dir\"/*; do\n\
         [ -s \"$file\" ] || continue\n            read -r cid < \"$file\" || continue\n\
         [ \"$cid\" != \"$id\" ] || recorded=1\n        done\n\
         [ -n \"$recorded\" ] || {{ failed=1; continue; }}\n\
         label=$(timeout --kill-after=5 10 {engine} inspect \
         --format '{{{{ index .Config.Labels \"org.uwe.invocation\" }}}}' \"$id\") || {{ failed=1; continue; }}\n\
         [ \"$label\" = \"$engine_tag\" ] || {{ failed=1; continue; }}\n\
         timeout --kill-after=5 20 {engine} rm --force \"$id\" > /dev/null 2>&1 || failed=1\n\
         done\n    [ -z \"$failed\" ] || return 1\n\
         left=$(timeout --kill-after=5 10 {engine} ps --all --quiet --no-trunc \
         --filter \"label=org.uwe.invocation=$engine_tag\") || return 1\n\
         [ -z \"$left\" ] || return 1\n    mark_engine 0 || return 1\n\
         rm -rf \"$engine_dir\"\n    engine_done=1\n}}\n\
         trap engine_clean EXIT\ntrap 'exit 143' TERM INT HUP\nmark_engine 1 || exit {NOT_SEEN}\n",
    )
}

pub(crate) fn engine_launch(container: &Container, script: String, index: usize) -> String {
    let Container::Engine(engine) = container else {
        return script;
    };
    let command = format!("{} 'run' '--init'", quote(&engine.program));
    script.replace(&command, &format!(
        "{command} '--label' \"org.uwe.invocation=$engine_tag\" '--cidfile' \"$engine_dir/{index}\""
    ))
}

pub(crate) fn engine_finish(container: &Container) -> &'static str {
    match container {
        Container::Engine(_) => "engine_clean || exit 125\n",
        _ => "",
    }
}

/// The exit code that a job records when the node does not see the whole wrapper of its task
/// in time, as Docker gives 125 when it cannot run a container.
pub const NOT_SEEN: i32 = 125;

/// How long a job waits for the node to see the whole wrapper of its task, in seconds.
const SEEN_GRACE: u64 = 60;

/// The lines that wait until the node sees each file at its length in bytes.
fn wait_for(files: &[(PathBuf, u64)], exit: &str) -> String {
    let checks: Vec<String> = (files.iter())
        .map(|(path, size)| format!("seen {} {size}", quote(&path.to_string_lossy())))
        .collect();
    format!(
        "seen() {{ [ \"$(stat -c %s \"$1\" 2> /dev/null)\" = \"$2\" ]; }}\n\
         waited=0\n\
         until {}; do\n    \
         if [ $waited -ge {SEEN_GRACE} ]; then\n        \
         echo \"uwe: after {SEEN_GRACE} s, the node $(hostname) still does not see the whole \
         wrapper of the task\" >&2\n        \
         echo {NOT_SEEN} > {exit}\n        \
         exit 0\n    \
         fi\n    \
         sleep 1\n    \
         waited=$((waited + 1))\n\
         done\n",
        checks.join(" && ")
    )
}

/// The line that makes every file in the folder of an attempt durable before the job records
/// its end, so that the machine of uwe, which reads the records and outputs next, sees
/// them whole on a shared file system. `sync` with files syncs only those files.
fn durable(root: &Path) -> String {
    format!(
        "find {} -type f -exec sync -- {{}} + 2> /dev/null\n",
        quote(&root.to_string_lossy())
    )
}

/// The line that starts the clock of the task, which [`timed_out`] reads, after the job waited
/// for its files.
pub(crate) fn clock(time: Option<u64>) -> &'static str {
    match time {
        Some(_) => "SECONDS=0\n",
        None => "",
    }
}

/// The start of a command that stops it at the time of its task, then kills it after a grace.
pub(crate) fn timeout(time: Option<u64>) -> String {
    match time {
        Some(seconds) => format!("timeout --kill-after={STOP_GRACE} {seconds} "),
        None => String::new(),
    }
}

/// The line that records a container that needed the kill after its time as out of time too.
pub(crate) fn timed_out(time: Option<u64>) -> String {
    match time {
        Some(seconds) => {
            format!("[ $status -eq 137 ] && [ $SECONDS -ge {seconds} ] && status={TIMED_OUT}\n")
        }
        None => String::new(),
    }
}

/// The command that runs the wrapper of `run` in its container.
pub(crate) fn command(container: &Container, run: &ContainerRun<'_>, gpus: bool) -> Vec<String> {
    match container {
        Container::Apptainer(program) => apptainer(program, run, gpus),
        Container::Engine(engine) => {
            let mut command = vec![engine.program.clone()];
            let mut arguments = run.arguments(engine);
            arguments.insert(1, "--init".into());
            command.extend(arguments);
            command
        }
    }
}

/// Refuses binds of `run` that the command of `container` cannot carry.
pub(crate) fn check_binds(
    container: &Container,
    run: &ContainerRun<'_>,
) -> Result<(), ExecutorError> {
    let apptainer = matches!(container, Container::Apptainer(_));
    (run.binds().iter()).try_for_each(|bind| executor::local::check_volume(bind, apptainer))
}

/// The command of Apptainer: a container with its own `/tmp`, home and environment, which sees
/// the scratch directory at the same path, the work directory, and the other mounts.
fn apptainer(program: &str, run: &ContainerRun<'_>, gpus: bool) -> Vec<String> {
    let start = match run.access.run_as {
        Some(_) => run.start().unwrap_or_else(|| "/".to_owned()),
        None => run.inside(),
    };
    let mut command = vec![
        program.to_owned(),
        "exec".into(),
        "--containall".into(),
        "--pwd".into(),
        start,
    ];
    if run.access.run_as.is_some() {
        command.push("--writable-tmpfs".into());
    }
    if run.offline {
        command.extend(["--net".into(), "--network".into(), "none".into()]);
    }
    for bind in run.binds() {
        command.extend(["--bind".into(), executor::local::volume(&bind)]);
    }
    if gpus {
        command.push("--nv".into());
    }
    command.push(image(&run.image.reference));
    command.extend(["sh".into(), run.script()]);
    command
}

/// The image as Apptainer names it: images of registries get `docker://`, while a path, an
/// image archive or an address with its own scheme stays as it is.
fn image(reference: &str) -> String {
    let local = reference.starts_with('/') || reference.ends_with(".sif");
    let archive = crate::images::archive_path(reference).is_some();
    match local || archive || reference.contains("://") {
        true => reference.to_owned(),
        false => format!("docker://{reference}"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use executor::process::Mount;
    use executor::{Access, EngineKind, Staging};
    use task_model::{Accelerator, FORMAT, Image, Placement, TaskSpec};

    use super::*;

    #[test]
    fn preserves_name_conflicts() {
        use std::os::unix::fs::PermissionsExt;
        for mode in ["collision", "replacement", "owned"] {
            let root = tempfile::tempdir().unwrap();
            let engine = root.path().join("engine");
            std::fs::write(root.path().join("mode"), mode).unwrap();
            std::fs::write(
                &engine,
                r#"#!/bin/bash
state=$(dirname "$0")
id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
case "$1" in
run)
    shift
    while [ $# -gt 0 ]; do
        case "$1" in --label) label=$2; shift ;; --cidfile) cid=$2; shift ;; esac
        shift
    done
    echo preserved > "$state/unrelated"
    [ "$(cat "$state/mode")" != collision ] || exit 125
    echo "$id" > "$cid"
    echo "${label#*=}" > "$state/label"
    touch "$state/owned"
    [ "$(cat "$state/mode")" != replacement ] || rm "$state/owned"
    ;;
ps)
    [ ! -e "$state/owned" ] || echo "$id"
    ;;
inspect) cat "$state/label" ;;
rm)
    [ "${@: -1}" = "$id" ] || { rm -f "$state/unrelated"; exit 1; }
    echo "$id" > "$state/removed"
    rm -f "$state/owned"
    ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o755)).unwrap();
            let container = Container::Engine(EngineCommand::docker(engine.to_str().unwrap()));
            let marker = root.path().join("proof");
            let launch = engine_launch(
                &container,
                format!(
                    "{} 'run' '--init' '--name' 'taken' image",
                    quote(engine.to_str().unwrap())
                ),
                0,
            );
            let script = format!(
                "{}{}\nstatus=$?\nengine_clean || exit 1\nexit \"$status\"\n",
                engine_guard(&container, &["taken"], &quote(marker.to_str().unwrap()), ""),
                launch
            );
            let output = std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(if mode == "collision" { 125 } else { 0 }),
                "{output:?}"
            );
            assert!(root.path().join("unrelated").exists(), "{mode}");
            assert_eq!(root.path().join("removed").exists(), mode == "owned");
            assert_eq!(std::fs::read_to_string(marker).unwrap(), "0\n");
        }
    }

    fn spec(workdir: Option<&str>) -> TaskSpec {
        TaskSpec {
            run_as: None,
            format: FORMAT,
            namespace: String::new(),
            image: Some(Image {
                reference: "debian@sha256:ab".into(),
                platform: None,
            }),
            arguments: vec!["bash".into(), "-c".into(), "true".into()],
            workdir: workdir.map(str::to_owned),
            environment: BTreeMap::new(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            output_manifest: None,
            stdin: None,
            containers: Vec::new(),
            replaces_entrypoint: false,
            success_codes: Default::default(),
        }
    }

    fn run<'a>(
        image: &'a Image,
        mounts: &'a [Mount],
        workdir: Option<&'a str>,
    ) -> ContainerRun<'a> {
        ContainerRun {
            name: "uwe-run-P-1-1",
            image,
            root: Path::new("/shared/scratch/run-P-1-1"),
            workdir,
            mounts,
            owner: (1000, 100),
            cpus: 2,
            memory: Some(3 << 30),
            offline: false,
            wrapper_path: None,
            access: &CALLER,
        }
    }

    /// How a container of a task runs that runs as the user who runs uwe.
    static CALLER: Access = Access {
        run_as: None,
        user: None,
        capabilities: Vec::new(),
        hand_back: None,
    };

    #[test]
    fn preserves_gpu_types() {
        let spec = spec(None);
        let staging = Staging::default();
        let mut placement = Placement {
            accelerators: vec![Accelerator {
                count: 2,
                kind: Some("a100_80gb".into()),
            }],
            ..Placement::default()
        };
        check_gpus(&placement).unwrap();
        let options = sbatch_options(
            Job {
                name: "typed",
                spec: &spec,
                staging: &staging,
                placement: &placement,
            },
            Path::new("/scratch"),
            0,
            &[],
        );
        assert!(options.contains(&"--gpus=a100_80gb:2".to_owned()));
        placement.accelerators[0].kind = Some("mi250".into());
        assert!(matches!(
            check_gpus(&placement),
            Err(ExecutorError::Unsupported(_))
        ));
    }

    #[test]
    fn sizes_engine_memory() {
        let container = Container::Engine(EngineCommand::docker("docker"));
        let mut spec = spec(None);
        spec.environment.insert(
            "UWE_CONTAINER_FLAGS".into(),
            task_model::EnvironmentValue::Literal("{\"shm\":1073741824}".into()),
        );
        let bytes = shared_memory(&container, &spec).unwrap();
        let image = spec.image.as_ref().unwrap();
        let run = run(image, &[], None);
        let script = size_memory(
            &container,
            job_script(&container, &run, false, None, 0),
            bytes,
        );
        assert!(script.contains("'run' '--init' '--shm-size=1073741824'"));
        assert!(shared_memory(&Container::Apptainer("apptainer".into()), &spec).is_err());
    }

    #[test]
    fn requests_task_resources() {
        let spec = spec(None);
        let staging = Staging::default();
        let placement = Placement {
            cpus: 2,
            memory_bytes: Some((3 << 30) + 1),
            time_seconds: Some(90_061),
            accelerators: vec![Accelerator {
                count: 1,
                kind: None,
            }],
            queue: Some("short".into()),
            ..Placement::default()
        };
        let job = Job {
            name: "run-P-1-1",
            spec: &spec,
            staging: &staging,
            placement: &placement,
        };
        let root = Path::new("/shared/scratch/run-P-1-1");
        let options = sbatch_options(job, root, 0, &["--account=lab".into()]);
        let expected = [
            "--parsable",
            "--job-name=uwe-run-P-1-1",
            "--chdir=/shared/scratch/run-P-1-1",
            "--output=/shared/scratch/run-P-1-1/control/slurm.log",
            "--nodes=1",
            "--ntasks=1",
            "--cpus-per-task=2",
            "--mem=3073M",
            "--time=1-01:01:01",
            "--gpus=1",
            "--partition=short",
            "--account=lab",
        ];
        assert_eq!(options, expected);
        // The job gets more time than its task, for staging.
        let options = sbatch_options(job, root, 600, &[]);
        assert!(
            options.contains(&"--time=1-01:11:01".to_owned()),
            "{options:?}"
        );
    }

    /// The CPUs of nf-slurm-no-memory's recorded jobs, at its default of 4 GB per CPU and at
    /// 8, and never a memory option.
    #[test]
    fn trades_memory_cpus() {
        let spec = spec(None);
        let staging = Staging::default();
        let root = Path::new("/shared/scratch/run-P-1-1");
        let tasks = [
            ("BIG_MEMORY", 2, Some(10u64 << 30)),
            ("MANY_CPUS", 4, Some(2 << 30)),
            ("NO_MEMORY", 1, None),
            ("ODD_MEMORY", 1, Some(4097 << 20)),
        ];
        let recorded = [
            (4.0, include_str!("../tests/fixtures/nf_slurm_default.txt")),
            (
                8.0,
                include_str!("../tests/fixtures/nf_slurm_per_core_8.txt"),
            ),
        ];
        for (gb, text) in recorded {
            for (process, cpus, memory) in tasks {
                let placement = Placement {
                    cpus,
                    memory_bytes: memory,
                    ..Placement::default()
                };
                let job = Job {
                    name: process,
                    spec: &spec,
                    staging: &staging,
                    placement: &placement,
                };
                let mut options = sbatch_options(job, root, 0, &[]);
                per_cpu_memory(&mut options, gb);
                let header = format!("#SBATCH -J nf-{process}\n");
                let block = text.split("== ").find(|block| block.contains(&header));
                let block = block.expect("a recorded job");
                // Nextflow writes no `-c` line for one CPU.
                let asked = (block.lines())
                    .find_map(|line| line.strip_prefix("#SBATCH -c "))
                    .map_or(1, |count| count.parse().expect("a count"));
                let expected = format!("--cpus-per-task={asked}");
                assert!(
                    options.contains(&expected),
                    "{process} at {gb}: {options:?}"
                );
                assert!(!options.iter().any(|option| option.starts_with("--mem")));
                assert!(!block.contains("--mem"));
            }
        }
    }

    #[test]
    fn apptainer_mounts_folders() {
        let image = spec(None).image.expect("an image");
        let mounts = [Mount {
            source: PathBuf::from("/shared/store/cas"),
            target: "/shared/store/cas".into(),
            read_only: true,
        }];
        let script = job_script(
            &Container::Apptainer("apptainer".into()),
            &run(&image, &mounts, Some("/data")),
            true,
            None,
            100,
        );
        let expected = "\ndone\n\
            'apptainer' 'exec' '--containall' '--pwd' '/data' \
            '--bind' '/shared/scratch/run-P-1-1:/shared/scratch/run-P-1-1' \
            '--bind' '/shared/scratch/run-P-1-1/work:/data' \
            '--bind' '/shared/store/cas:/shared/store/cas:ro' '--nv' \
            'docker://debian@sha256:ab' 'sh' \
            '/shared/scratch/run-P-1-1/control/wrapper.sh'\n\
            status=$?\n\
            find '/shared/scratch/run-P-1-1' -type f -exec sync -- {} + 2> /dev/null\n";
        assert!(script.contains(expected), "{script}");
        // The job waits for the node to see the whole wrapper, and records the end.
        assert!(
            script.contains("until seen '/shared/scratch/run-P-1-1/control/wrapper.sh' 100; do\n"),
            "{script}"
        );
        assert!(
            script.ends_with("echo $status > '/shared/scratch/run-P-1-1/control/container-exit'\n"),
            "{script}"
        );
        // A task that runs as its image says starts in its `workdir`, which is no mount, with a
        // file system that it may write.
        let access = Access {
            run_as: Some(task_model::RunAs::default()),
            ..Access::default()
        };
        let as_image = ContainerRun {
            access: &access,
            ..run(&image, &[], Some("/data"))
        };
        let script = job_script(
            &Container::Apptainer("apptainer".into()),
            &as_image,
            false,
            None,
            100,
        );
        let expected = "'apptainer' 'exec' '--containall' '--pwd' '/data' '--writable-tmpfs' \
            '--bind' '/shared/scratch/run-P-1-1:/shared/scratch/run-P-1-1' 'docker://";
        assert!(script.contains(expected), "{script}");
        // A task without network gets only loopback.
        let offline = ContainerRun {
            offline: true,
            ..run(&image, &[], None)
        };
        let isolated = command(&Container::Apptainer("singularity".into()), &offline, false);
        assert!(
            isolated
                .windows(3)
                .any(|words| words == ["--net", "--network", "none"])
        );
        let script = job_script(
            &Container::Apptainer("apptainer".into()),
            &offline,
            false,
            None,
            100,
        );
        assert!(
            script.contains(
                "'exec' '--containall' '--pwd' '/shared/scratch/run-P-1-1/work' \
                             '--net' '--network' 'none' "
            ),
            "{script}"
        );
        assert_eq!(super::image("/images/tool.sif"), "/images/tool.sif");
        assert_eq!(super::image("oras://host/tool:1"), "oras://host/tool:1");
    }

    #[test]
    fn refuses_split_binds() {
        let image = spec(None).image.expect("an image");
        let apptainer = Container::Apptainer("apptainer".into());
        let docker = Container::Engine(EngineCommand::docker("docker"));
        let mount = |target: &str| Mount {
            source: PathBuf::from("/shared/store/cas"),
            target: target.into(),
            read_only: true,
        };
        let comma = [mount("/data/a,b")];
        let error = check_binds(&apptainer, &run(&image, &comma, None)).unwrap_err();
        assert!(matches!(error, ExecutorError::Unsupported(_)), "{error}");
        assert!(error.to_string().contains("/data/a,b"), "{error}");
        // The `--volume` of an engine splits only at `:`.
        assert!(check_binds(&docker, &run(&image, &comma, None)).is_ok());
        let colon = [mount("/data/a:b")];
        assert!(check_binds(&docker, &run(&image, &colon, None)).is_err());
        assert!(check_binds(&apptainer, &run(&image, &colon, None)).is_err());
        let plain = [mount("/data/a b")];
        assert!(check_binds(&apptainer, &run(&image, &plain, None)).is_ok());
    }

    #[test]
    fn podman_enforces_limits() {
        let image = spec(None).image.expect("an image");
        let engine = EngineCommand {
            program: "podman".into(),
            kind: EngineKind::Podman,
            rootless: true,
        };
        let script = job_script(
            &Container::Engine(engine),
            &run(&image, &[], None),
            false,
            None,
            100,
        );
        let command = (script.lines())
            .find(|line| line.starts_with("'podman'"))
            .expect("the command");
        let expected = "'podman' 'run' '--init' '--label' \"org.uwe.invocation=$engine_tag\" \
            '--cidfile' \"$engine_dir/0\" '--rm' '--name' 'uwe-run-P-1-1' \
            '--entrypoint' 'sh' '--userns=keep-id' '--user' '1000:100' \
            '--cap-drop' 'ALL' '--security-opt' 'no-new-privileges' \
            '--volume' '/shared/scratch/run-P-1-1:/shared/scratch/run-P-1-1' \
            '--workdir' '/shared/scratch/run-P-1-1/work' '--cpus' '2' '--memory' '3221225472' \
            'debian@sha256:ab' '/shared/scratch/run-P-1-1/control/wrapper.sh'";
        assert_eq!(command, expected);
        // A task without network gets none.
        let offline = ContainerRun {
            offline: true,
            ..run(&image, &[], None)
        };
        let engine = EngineCommand::docker("docker");
        let script = job_script(&Container::Engine(engine), &offline, false, Some(90), 100);
        assert!(script.contains("'--network' 'none'"), "{script}");
        // A task with a time runs under `timeout`.
        assert!(
            script.contains("\nSECONDS=0\ntimeout --kill-after=10 90 'docker' 'run' '--init' "),
            "{script}"
        );
        assert!(
            script.contains(
                "\nstatus=$?\n[ $status -eq 137 ] && [ $SECONDS -ge 90 ] && status=124\nengine_clean || exit 125\nfind "
            ),
            "{script}"
        );
    }
}
