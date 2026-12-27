//! A job whose outputs exist runs again when an input is newer than its oldest output, as
//! Snakemake's default `mtime` trigger decides, unless the input is `ancient`.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::time::{Duration, SystemTime};

use workflow_graph::{Launch, Simulator, Writable, execute};

const SNAKEFILE: &str = r#"
rule all:
    input: "copy.txt", "kept.txt"

rule copy:
    input: "in.txt"
    output: "copy.txt"
    shell: "cat {input} > {output}"

rule keep:
    input: ancient("in.txt")
    output: "kept.txt"
    shell: "cat {input} > {output}"
"#;

#[test]
fn reuses_missing_intermediates() {
    for final_exists in [true, false] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("Snakefile"),
            r#"
rule all:
    input: "final"
rule seed:
    output: temp("intermediate")
    shell: "touch {output}"
rule finish:
    input: "intermediate"
    output: "final"
    shell: "cp {input} {output}"
"#,
        )
        .unwrap();
        if final_exists {
            std::fs::write(folder.path().join("final"), "current").unwrap();
        }
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let mut executor = Simulator::new(folder.path().join("simulator"));
        let result = execute("intermediates", driver.as_mut(), &mut executor);
        assert!(result.error.is_none(), "{:?}", result.error);
        let rules: Vec<_> = result
            .graph
            .nodes
            .iter()
            .map(|node| node.task.step.as_str())
            .collect();
        assert_eq!(
            rules,
            if final_exists {
                vec![]
            } else {
                vec!["seed", "finish", "all"]
            }
        );
    }
}

#[test]
fn reuses_checkpoint_results() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
def chosen(wildcards):
    return checkpoints.seed.get().output[0]
rule all:
    input: "final"
checkpoint seed:
    output: "choice"
    shell: "touch {output}"
rule finish:
    input: chosen
    output: "final"
    shell: "cp {input} {output}"
"#,
    )
    .unwrap();
    std::fs::write(folder.path().join("final"), "current").unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut executor = Simulator::new(folder.path().join("simulator"));
    let result = execute("checkpoint", driver.as_mut(), &mut executor);
    assert!(result.error.is_none(), "{:?}", result.error);
    assert!(result.graph.nodes.is_empty());
}

#[test]
fn reruns_newer_scripts() {
    for trigger in [None, Some("code"), Some("mtime")] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("Snakefile"),
            r#"
rule all:
    input: "final"
rule finish:
    output: "final"
    script: "make.py"
"#,
        )
        .unwrap();
        std::fs::write(folder.path().join("final"), "current").unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(folder.path().join("final"))
            .unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();
        std::fs::write(folder.path().join("make.py"), "print('changed')").unwrap();
        let mut profiles = Vec::new();
        if let Some(trigger) = trigger {
            let profile = folder.path().join("profile");
            std::fs::create_dir(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                format!("rerun-triggers: [{trigger}]\n"),
            )
            .unwrap();
            profiles.push(profile.to_string_lossy().into_owned());
        }
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            profiles,
            simulated: true,
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let mut executor = Simulator::new(folder.path().join("simulator"));
        let result = execute("script", driver.as_mut(), &mut executor);
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(
            result.graph.nodes.len(),
            if trigger == Some("mtime") { 0 } else { 2 }
        );
    }
}

#[test]
fn prefers_existing_inputs() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule all:
    input: "final"
rule seed:
    input: "absent"
    output: "seed"
    script: "seed.py"
rule finish:
    input: "seed"
    output: "final"
    shell: "cp {input} {output}"
"#,
    )
    .unwrap();
    std::fs::write(folder.path().join("seed"), "existing").unwrap();
    let file = std::fs::File::options()
        .write(true)
        .open(folder.path().join("seed"))
        .unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100))
        .unwrap();
    std::fs::write(folder.path().join("seed.py"), "print('changed')").unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut executor = Simulator::new(folder.path().join("simulator"));
    let result = execute("existing", driver.as_mut(), &mut executor);
    assert!(result.error.is_none(), "{:?}", result.error);
    let rules: Vec<_> = result
        .graph
        .nodes
        .iter()
        .map(|node| node.task.step.as_str())
        .collect();
    assert_eq!(rules, ["finish", "all"]);
}

/// The steps that a simulated run of the folder runs, with Snakemake's record of `copy.txt`
/// when given.
fn steps(input_age: u64, record: Option<&str>) -> Vec<String> {
    let scratch = tempfile::tempdir().expect("a temporary directory");
    let folder = scratch.path().join("workflow");
    std::fs::create_dir_all(&folder).expect("makes the folder");
    std::fs::write(folder.join("Snakefile"), SNAKEFILE).expect("writes the Snakefile");
    let now = SystemTime::now();
    let write = |name: &str, age: u64| {
        let path = folder.join(name);
        std::fs::write(&path, "x\n").expect("writes");
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("opens");
        file.set_modified(now - Duration::from_secs(age))
            .expect("sets the time");
    };
    write("copy.txt", 100);
    write("kept.txt", 100);
    write("in.txt", input_age);
    if let Some(record) = record {
        let folder = folder.join(".snakemake/metadata");
        std::fs::create_dir_all(&folder).expect("makes the folder");
        // The name of `copy.txt` in URL-safe Base64.
        std::fs::write(folder.join("Y29weS50eHQ="), record).expect("writes the record");
    }
    let launch = Launch {
        target: folder.clone(),
        scratch: scratch.path().to_path_buf(),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let mut executor = Simulator::new(scratch.path().join("simulator"));
    let execution = execute(&folder.to_string_lossy(), driver.as_mut(), &mut executor);
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let mut steps: Vec<String> = (execution.graph.nodes.iter())
        .map(|node| node.task.step.clone())
        .collect();
    steps.sort();
    steps
}

#[test]
fn reruns_newer_inputs() {
    // Snakemake 9.27 runs `copy` again for an input newer than its output, not `keep`.
    assert_eq!(steps(10, None), ["all", "copy"]);
    assert!(steps(1000, None).is_empty());
}

#[test]
fn reuses_identical_inputs() {
    // SHA-256 of "x\n", as Snakemake 9.27 records it for the input of `copy.txt`.
    let digest = "73cb3858a687a8494ca3323053016282f3dad39d42cf62ca4e79dda2aac7d9ac";
    let same = format!(r#"{{"input_checksums": {{"in.txt": "{digest}"}}}}"#);
    let other = r#"{"input_checksums": {"in.txt": "sha256:00"}}"#;
    assert!(steps(10, Some(&same)).is_empty());
    assert_eq!(steps(10, Some(other)), ["all", "copy"]);
}

const UPDATE: &str = r#"
rule all:
    input: "out.txt", "test.txt"

rule b:
    input: before_update("test.txt")
    output: "out.txt"
    shell: "cp {input} {output}"

rule a:
    input: "in.txt"
    output: update("test.txt")
    shell: "echo bar >> test.txt"
"#;

#[test]
fn copies_update_outputs() {
    let scratch = tempfile::tempdir().expect("a temporary directory");
    let folder = scratch.path().join("workflow");
    std::fs::create_dir_all(&folder).expect("makes the folder");
    std::fs::write(folder.join("Snakefile"), UPDATE).expect("writes the Snakefile");
    let now = SystemTime::now();
    for (name, age) in [("test.txt", 100), ("in.txt", 10)] {
        let path = folder.join(name);
        std::fs::write(&path, "x\n").expect("writes");
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("opens");
        file.set_modified(now - Duration::from_secs(age))
            .expect("sets the time");
    }
    let launch = Launch {
        target: folder.clone(),
        scratch: scratch.path().to_path_buf(),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let mut executor = Simulator::new(scratch.path().join("simulator"));
    let execution = execute(&folder.to_string_lossy(), driver.as_mut(), &mut executor);
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let task = |step: &str| {
        let node = execution
            .graph
            .nodes
            .iter()
            .find(|node| node.task.step == step);
        node.map(|node| node.task.clone())
            .expect("the task of the step")
    };
    // Snakemake 9.27 appends to test.txt, so `a` gets a copy of it to change (its
    // test_update_flag); `b` reads it without waiting for `a`.
    let a = task("a");
    let copy = a.inputs.iter().find(|input| input.path == "test.txt");
    assert_eq!(copy.map(|input| input.writable), Some(Writable::Copy));
    let b = execution
        .graph
        .nodes
        .iter()
        .find(|node| node.task.step == "b");
    let b = b.expect("the task of b");
    assert!(
        execution
            .graph
            .edges
            .iter()
            .all(|edge| edge.to != b.task.id),
        "{:?}",
        execution.graph.edges
    );
}

#[test]
fn isolates_update_inputs() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    for (path, content) in [("a/data.txt", "first\n"), ("b/data.txt", "second\n")] {
        let path = folder.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("makes folders");
        std::fs::write(path, content).expect("writes");
    }
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule copy:
    input: before_update("a/data.txt"), before_update("b/data.txt")
    output: "out.txt"
    shell: "cat {input} > {output}"
"#,
    )
    .expect("writes the Snakefile");
    let launch = Launch {
        target: folder.path().to_owned(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let tasks = driver.start().expect("starts");
    assert_eq!(tasks.len(), 1);
    let input = |path: &str| {
        tasks[0]
            .inputs
            .iter()
            .find(|input| input.path == path)
            .expect("an input")
    };
    let first = input("a/data.txt");
    let second = input("b/data.txt");
    assert_ne!(first.source, second.source);
    std::fs::write(folder.path().join("a/data.txt"), "changed\n").expect("updates the source");
    assert_eq!(
        std::fs::read(&first.source).expect("reads snapshot"),
        b"first\n"
    );
    assert_eq!(
        std::fs::read(&second.source).expect("reads snapshot"),
        b"second\n"
    );
}

#[test]
fn reruns_changed_checkpoints() {
    use workflow_graph::{Driver, Files, LocalFiles, Outcome, OutputFile, Task};

    let folder = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
def selected(wildcards):
    with open(checkpoints.pick.get().output[0]) as manifest:
        return manifest.read().strip() + ".txt"
rule aggregate:
    input: selected
    output: "aggregate.txt"
    shell: "cat {input} > {output}"
checkpoint pick:
    input: "source.txt"
    output: "selection.txt"
    shell: "cp {input} {output}"
"#,
    )
    .expect("writes the Snakefile");
    for (path, content) in [
        ("source.txt", "A"),
        ("A.txt", "first\n"),
        ("B.txt", "second\n"),
    ] {
        std::fs::write(folder.path().join(path), content).expect("writes an input");
    }
    let launch = Launch {
        target: folder.path().to_owned(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let complete = |driver: &mut dyn Driver, task: &Task, bytes: &[u8]| {
        let made = folder.path().join(format!("made-{}", task.id));
        std::fs::write(&made, bytes).expect("writes task output");
        let next = driver
            .complete(Outcome {
                id: task.id,
                files: vec![OutputFile {
                    path: task.outputs[0].clone(),
                    location: made.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                }],
                ..Outcome::default()
            })
            .expect("accepts the output");
        for delivery in driver.deliveries() {
            LocalFiles.deliver(&delivery).expect("delivers output");
            driver.delivered(&delivery).expect("acknowledges delivery");
        }
        next
    };
    let mut first = snakemake_runtime::driver(&launch).expect("a driver");
    let tasks = first.start().expect("starts the first run");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "pick");
    let tasks = complete(first.as_mut(), &tasks[0], b"A");
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].inputs.iter().any(|input| input.path == "A.txt"));
    assert!(complete(first.as_mut(), &tasks[0], b"first\n").is_empty());
    first.finish().expect("finishes the first run");

    let now = SystemTime::now();
    std::fs::write(folder.path().join("source.txt"), "B").expect("changes the checkpoint source");
    for (path, age) in [("selection.txt", 100), ("source.txt", 10)] {
        std::fs::File::options()
            .write(true)
            .open(folder.path().join(path))
            .expect("opens")
            .set_modified(now - Duration::from_secs(age))
            .expect("sets the time");
    }
    std::fs::remove_file(folder.path().join("aggregate.txt")).expect("removes only the aggregate");
    let mut second = snakemake_runtime::driver(&launch).expect("a driver");
    let tasks = second
        .start()
        .expect("plans without reading the stale manifest");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "pick");
    let checkpoint = tasks[0].id;
    let tasks = complete(second.as_mut(), &tasks[0], b"B");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "aggregate");
    assert!(tasks[0].after.contains(&checkpoint));
    let input = tasks[0]
        .inputs
        .iter()
        .find(|input| input.path == "B.txt")
        .expect("the selected input");
    let bytes = std::fs::read(&input.source).expect("reads selected bytes");
    assert_eq!(bytes, b"second\n");
    assert!(complete(second.as_mut(), &tasks[0], &bytes).is_empty());
    second.finish().expect("finishes the second run");
    assert_eq!(
        std::fs::read(folder.path().join("aggregate.txt")).expect("reads result"),
        b"second\n"
    );
    std::fs::remove_file(folder.path().join("aggregate.txt")).expect("removes the aggregate again");
    let mut third = snakemake_runtime::driver(&launch).expect("a driver");
    let tasks = third
        .start()
        .expect("uses the checkpoint that is up to date");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "aggregate");
    assert!(tasks[0].inputs.iter().any(|input| input.path == "B.txt"));
    assert!(complete(third.as_mut(), &tasks[0], b"second\n").is_empty());
    third.finish().expect("finishes the third run");
}

/// Sets the time of a file, or of a link itself, to `hours` before now.
fn age(path: &std::path::Path, hours: u64) {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    let time = SystemTime::now() - Duration::from_secs(hours * 3600);
    let seconds = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let stamp = Timespec {
        tv_sec: seconds,
        tv_nsec: 0,
    };
    let times = Timestamps {
        last_access: stamp,
        last_modification: stamp,
    };
    utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW).unwrap();
}

/// As in Snakemake's test_symlink_time_handling, an output link counts by its own time and an
/// input link by the later of its own and its target's, so the job runs again.
#[test]
fn compares_link_times() {
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name);
    std::fs::write(
        path("Snakefile"),
        "rule make:\n    input: 'input_link'\n    output: 'output_link'\n    shell: 'ln -s {input} {output}'\n",
    )
    .unwrap();
    std::fs::write(path("input_file"), "").unwrap();
    std::os::unix::fs::symlink("input_file", path("input_link")).unwrap();
    std::os::unix::fs::symlink("input_link", path("output_link")).unwrap();
    age(&path("input_file"), 1);
    age(&path("input_link"), 4);
    age(&path("output_link"), 2);
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    assert_eq!(tasks.len(), 1, "the output is older than the input");
}

/// Snakemake 9.27 takes an output without metadata, like one that it did not make, as up to
/// date: "Nothing to be done", with a note on the missing metadata.
#[test]
fn keeps_unrecorded_outputs() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        "rule a:\n    output: 'a.txt'\n    params: x=1\n    shell: 'echo new > {output}'\n",
    )
    .unwrap();
    std::fs::write(folder.path().join("a.txt"), "old").unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    assert!(tasks.is_empty(), "{tasks:?}");
}

/// Snakemake 9.27 runs test_uncreatable_checkpoint_input: the output of the checkpoint is
/// there, so the checkpoint does not run and its missing input does not matter.
#[test]
fn reads_present_checkpoints() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        "with open('a.txt', 'w') as f:\n    f.write('a\\nb\\n')\ndef names(wildcards):\n    return open(checkpoints.a.get(**wildcards).output[0]).read().split()\nrule all:\n    input: lambda wildcards: [f'file/{i}' for i in names(wildcards)]\ncheckpoint a:\n    input: 'not-even-exists'\n    output: 'a.txt'\n    shell: 'true'\nrule i:\n    output: touch('file/{i}')\n",
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    let steps: Vec<_> = tasks.iter().map(|task| task.step.as_str()).collect();
    assert_eq!(steps, ["i", "i"]);
}

/// A changed job whose temporary input is gone runs after the job that makes it again, with a
/// task that reads the new file and has the resources for its size.
#[test]
fn rebuilds_changed_tasks() {
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name);
    std::fs::write(path("raw.txt"), "raw").unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: path("scratch"),
        ..Launch::default()
    };
    for (command, expected) in [
        ("first", &["map", "call"][..]),
        ("first", &[]),
        ("second", &["map", "call"]),
    ] {
        let snakefile = format!(
            "rule call:\n    input: 'x.bam'\n    output: 'x.vcf'\n    params: half=lambda wildcards, input: input.size / 2\n    resources: size=lambda wildcards, input: input.size\n    shell: '{command} {{resources.size}} {{params.half}}'\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    shell: 'unused'\n"
        );
        std::fs::write(path("Snakefile"), snakefile).unwrap();
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let mut tasks = driver.start().unwrap();
        assert_eq!(tasks.len(), expected.len().min(1), "{command}: {tasks:?}");
        for step in expected {
            assert_eq!(tasks.len(), 1);
            let task = tasks.remove(0);
            assert_eq!(task.step, *step);
            let made = path(&format!("{command}-{step}"));
            std::fs::write(&made, "made").unwrap();
            if *step == "call" {
                let input = task.inputs.iter().find(|input| input.path == "x.bam");
                let source = path(&format!("{command}-map"));
                assert_eq!(input.unwrap().source, source.to_string_lossy());
                let script = task.script.unwrap_or_default();
                assert!(script.contains(&format!("{command} 4 2.0")), "{script}");
            }
            let file = workflow_graph::OutputFile {
                path: task.outputs[0].clone(),
                location: made.to_string_lossy().into_owned(),
                ..Default::default()
            };
            let outcome = workflow_graph::Outcome {
                id: task.id,
                files: vec![file],
                ..Default::default()
            };
            tasks = driver.complete(outcome).unwrap();
            for delivery in driver.deliveries() {
                workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
                driver.delivered(&delivery).unwrap();
            }
        }
        driver.finish().unwrap();
        assert!(!path("x.bam").exists());
    }
}

/// The first tasks of a run of `snakefile` in a folder with files of the given ages in hours.
fn first_steps(snakefile: &str, files: &[(&str, u64)]) -> Vec<String> {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    for (name, hours) in files {
        std::fs::write(folder.path().join(name), name).unwrap();
        age(&folder.path().join(name), *hours);
    }
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    tasks.into_iter().map(|task| task.step).collect()
}

/// Newer raw data counts through files that are gone, like temporary ones: Snakemake 9.27
/// gives a job without outputs the time of the jobs that read them (`update_output_mintime`).
#[test]
fn notices_newer_sources() {
    let snakefile = "rule all:\n    input: 'c.txt'\nrule one:\n    input: 'raw.txt'\n    output: temp('a.txt')\n    shell: 'unused'\nrule two:\n    input: 'a.txt'\n    output: 'b.txt'\n    shell: 'unused'\nrule three:\n    input: 'b.txt'\n    output: 'c.txt'\n    shell: 'unused'\n";
    let newer = [("raw.txt", 1), ("c.txt", 2)];
    assert_eq!(first_steps(snakefile, &newer), ["one"]);
    let older = [("raw.txt", 3), ("c.txt", 2)];
    assert!(first_steps(snakefile, &older).is_empty(), "nothing changed");
    let ancient = snakefile.replace("'raw.txt'", "ancient('raw.txt')");
    assert!(first_steps(&ancient, &newer).is_empty(), "ancient input");
}

/// Of several readers of a missing file, Snakemake 9.27 takes the time of the first one in
/// its plan; its dry runs of this workflow do the same in both orders.
#[test]
fn follows_first_reader() {
    for (targets, expected) in [
        ("'new.txt', 'old.txt'", &[][..]),
        ("'old.txt', 'new.txt'", &["map"]),
    ] {
        let snakefile = format!(
            "rule all:\n    input: {targets}\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    shell: 'unused'\nrule call:\n    input: 'x.bam'\n    output: '{{name}}.txt'\n    wildcard_constraints: name='old|new'\n    shell: 'unused'\n"
        );
        let files = [("raw.txt", 2), ("new.txt", 1), ("old.txt", 3)];
        assert_eq!(first_steps(&snakefile, &files), expected, "{targets}");
    }
}

/// Snakemake 9.27 gives a folder the time of its `.snakemake_timestamp`, as output and as
/// input, also beside a script: what changed in the folder after its job ended does not count.
#[test]
fn reads_folder_stamps() {
    let output = "rule all:\n    input: 'parts'\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    shell: 'unused'\nrule split:\n    input: 'x.bam'\n    output: directory('parts')\n    shell: 'unused'\n";
    let input = "rule join:\n    input: 'parts'\n    output: 'out.txt'\n    shell: 'unused'\n";
    let script = "rule make:\n    output: directory('parts')\n    script: 'make.py'\n";
    for (snakefile, file, expected) in [
        (output, "raw.txt", 1),
        (input, "out.txt", 0),
        (script, "make.py", 1),
    ] {
        let folder = tempfile::tempdir().unwrap();
        let path = |name: &str| folder.path().join(name);
        std::fs::write(path("Snakefile"), snakefile).unwrap();
        std::fs::create_dir(path("parts")).unwrap();
        for name in [file, "parts/.snakemake_timestamp"] {
            std::fs::write(path(name), name).unwrap();
        }
        age(&path("parts/.snakemake_timestamp"), 3);
        age(&path(file), 2);
        age(&path("parts"), 1);
        let launch = Launch {
            target: folder.path().into(),
            scratch: path("scratch"),
            ..Launch::default()
        };
        let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
        assert_eq!(tasks.len(), expected, "{file}");
    }
}

/// While the temporary input of a job is gone, its text and the params known without the input
/// tell of a change, as Snakemake 9.27 compares the text of the rule and not its command. So a
/// changed variable in braces is not noticed, as there.
#[test]
fn compares_known_parts() {
    let rule = |directive: &str, shell: &str| {
        format!(
            "import os\nTOOL = 'old'\nrule call:\n    input: 'x.bam'\n    output: 'x.vcf'\n    {directive}\n    shell: '{shell}'\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    shell: 'unused'\n"
        )
    };
    for directive in [
        "params: x=lambda wildcards, input: '--large file' if input.size > 2 else ''",
        "params: x=lambda wildcards, input: TOOL if os.path.exists(input[0]) else 'pending'",
        "params: x=lambda wildcards, input: 'some' if 0 < input.size < 100 else 'none'",
        "params: x=lambda wildcards, resources: resources.mem_mb, y='known'\n    resources: mem_mb=lambda wildcards, input: 5 if input.size == 4 else 6",
    ] {
        let first = rule(directive, "{TOOL} {params.x}");
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
        assert_eq!(
            ran_steps(folder.path(), &first),
            ["map", "call"],
            "{directive}"
        );
        let none: [&str; 0] = [];
        assert_eq!(ran_steps(folder.path(), &first), none, "{directive}");
        let variable = first.replace("'old'", "'new'");
        assert_eq!(ran_steps(folder.path(), &variable), none, "{directive}");
        let text = rule(directive, "{TOOL} -v {params.x}");
        assert_eq!(
            ran_steps(folder.path(), &text),
            ["map", "call"],
            "{directive}"
        );
        let param = text.replace("'known'", "'other'");
        let expected: &[&str] = if param == text { &[] } else { &["map", "call"] };
        assert_eq!(ran_steps(folder.path(), &param), expected, "{directive}");
    }
}

/// A job that cannot be built while its temporary input is gone runs again, since nothing tells
/// whether it changed; an error that has nothing to do with the input shows once it is there.
#[test]
fn repeats_unbuilt_jobs() {
    let snakefile = "config['mode'] = 'fast'\nrule call:\n    input: 'x.bam'\n    output: 'x.vcf'\n    params: x=lambda wildcards, input: open(input[0]).read(), y='old'\n    container: 'docker://debian:11'\n    shell: 'unused'\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    shell: 'unused'\n";
    for (before, after) in [("'old'", "'new'"), ("debian:11", "debian:12"), ("", "")] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
        assert_eq!(ran_steps(folder.path(), snakefile), ["map", "call"]);
        let changed = snakefile.replace(before, after);
        assert_eq!(
            ran_steps(folder.path(), &changed),
            ["map", "call"],
            "{after}"
        );
    }
    let snakefile = snakefile.replace(", input: open(input[0]).read()", ": config['mode']");
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    assert_eq!(ran_steps(folder.path(), &snakefile), ["map", "call"]);
    assert!(ran_steps(folder.path(), &snakefile).is_empty());
    let broken = snakefile.replace("config['mode'] = 'fast'", "");
    let error = try_steps(folder.path(), &broken).unwrap_err();
    assert!(error.message.contains("KeyError"), "{}", error.message);
}

/// With a checkpoint, `allowed-rules` says which rules run, also when another one changed or
/// cannot be built.
#[test]
fn leaves_forbidden_rules() {
    let snakefile = "rule call:\n    input: 'x.bam'\n    output: 'x.vcf'\n    params: x=lambda wildcards, input: open(input[0]).read()\n    shell: 'unused'\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    shell: 'unused'\ncheckpoint pick:\n    output: 'pick.txt'\n    shell: 'unused'\n";
    let changed = snakefile.replace("lambda wildcards, input: open(input[0]).read()", "'new'");
    for second in [snakefile, &changed] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
        assert_eq!(ran_steps(folder.path(), snakefile), ["map", "call"]);
        let profile = folder.path().join("profiles/default");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("config.yaml"), "allowed-rules: [map]\n").unwrap();
        assert!(ran_steps(folder.path(), second).is_empty(), "{second}");
        // New raw data runs the allowed rule, and the result of the other one stays.
        let raw = (std::fs::File::options().write(true))
            .open(folder.path().join("raw.txt"))
            .unwrap();
        raw.set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        assert_eq!(ran_steps(folder.path(), second), ["map"], "{second}");
    }
}

/// A changed variable of an f-string counts also while the temporary input is gone, as
/// Snakemake 9.27 records the text that the f-string gave.
#[test]
fn notices_formatted_variables() {
    let snakefile = "TOOL = 'old'\nrule call:\n    input: 'x.bam'\n    output: 'x.vcf'\n    shell: f'{TOOL} {{input}}'\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    assert_eq!(ran_steps(folder.path(), snakefile), ["map", "call"]);
    assert!(ran_steps(folder.path(), snakefile).is_empty());
    let changed = snakefile.replace("'old'", "'new'");
    assert_eq!(ran_steps(folder.path(), &changed), ["map", "call"]);
}

/// A pipe or service is never there after a run, which is no missing input: the command of its
/// reader still counts as a whole, with its variables.
#[test]
fn compares_stream_readers() {
    for flag in ["pipe", "service"] {
        let snakefile = format!(
            "TOOL = 'old'\nrule read:\n    input: 'stream'\n    output: 'out.txt'\n    shell: '{{TOOL}} {{input}}'\nrule make:\n    output: {flag}('stream')\n    shell: 'unused'\n"
        );
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(ran_steps(folder.path(), &snakefile).len(), 1, "{flag}");
        assert!(ran_steps(folder.path(), &snakefile).is_empty(), "{flag}");
        let changed = snakefile.replace("'old'", "'new'");
        assert_eq!(ran_steps(folder.path(), &changed).len(), 1, "{flag}");
    }
}

/// Runs `snakefile` in `folder`, where each job writes four bytes, and gives the steps.
fn ran_steps(folder: &std::path::Path, snakefile: &str) -> Vec<String> {
    try_steps(folder, snakefile).unwrap()
}

fn try_steps(
    folder: &std::path::Path,
    snakefile: &str,
) -> Result<Vec<String>, workflow_graph::DriverError> {
    std::fs::write(folder.join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: folder.into(),
        scratch: folder.join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch)?;
    let mut steps = Vec::new();
    let mut tasks = driver.start()?;
    while let Some(task) = tasks.pop() {
        let made = folder.join(format!("made-{}", task.step));
        std::fs::write(&made, "made").unwrap();
        let file = workflow_graph::OutputFile {
            path: task.outputs[0].clone(),
            location: made.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let outcome = workflow_graph::Outcome {
            id: task.id,
            files: vec![file],
            ..Default::default()
        };
        tasks.extend(driver.complete(outcome)?);
        for delivery in driver.deliveries() {
            workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
            driver.delivered(&delivery).unwrap();
        }
        steps.push(task.step);
    }
    driver.finish()?;
    Ok(steps)
}

/// A checkpoint that runs again replaces its folder, as Snakemake removes the old one before the
/// job, so the jobs after it see only the files of the new run.
#[test]
fn forgets_old_folders() {
    use workflow_graph::{Driver, Files, LocalFiles, Outcome, OutputFile, Task};

    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name);
    std::fs::write(
        path("Snakefile"),
        r#"
import os
def parts(wildcards):
    folder = checkpoints.split.get().output[0]
    names = glob_wildcards(folder + "/{name}.txt").name
    return expand(folder + "/{name}.txt", name=sorted(names))
rule join:
    input: parts
    output: "joined.txt"
    params: old=lambda wildcards: os.path.exists("parts/b.txt")
    shell: "echo {params.old}"
checkpoint split:
    input: "raw.txt"
    output: directory("parts")
    shell: "unused"
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: path("scratch"),
        ..Launch::default()
    };
    let complete = |driver: &mut dyn Driver, task: &Task, made: &std::path::Path| {
        let file = OutputFile {
            path: task.outputs[0].clone(),
            location: made.to_string_lossy().into_owned(),
            directory: made.is_dir(),
            ..OutputFile::default()
        };
        let outcome = Outcome {
            id: task.id,
            files: vec![file],
            ..Outcome::default()
        };
        let next = driver.complete(outcome).unwrap();
        for delivery in driver.deliveries() {
            LocalFiles.deliver(&delivery).unwrap();
            driver.delivered(&delivery).unwrap();
        }
        next
    };
    for (second, minutes, old) in [("b.txt", 0, "echo True"), ("c.txt", 10, "echo False")] {
        std::fs::write(path("raw.txt"), second).unwrap();
        let raw = std::fs::File::options().write(true).open(path("raw.txt"));
        let time = SystemTime::now() + Duration::from_secs(minutes * 60);
        raw.unwrap().set_modified(time).unwrap();
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let split = driver.start().unwrap().remove(0);
        assert_eq!(split.step, "split");
        let made = path(&format!("made-{second}"));
        std::fs::create_dir(&made).unwrap();
        for name in ["a.txt", second] {
            std::fs::write(made.join(name), name).unwrap();
        }
        let join = complete(driver.as_mut(), &split, &made).remove(0);
        let read: Vec<_> = (join.inputs.iter().map(|input| input.path.as_str()))
            .filter(|input| input.starts_with("parts/"))
            .collect();
        assert_eq!(read, ["parts/a.txt", &format!("parts/{second}")]);
        assert_eq!(join.script.as_deref(), Some(old));
        let joined = path(&format!("joined-{second}"));
        std::fs::write(&joined, "joined").unwrap();
        assert!(complete(driver.as_mut(), &join, &joined).is_empty());
        driver.finish().unwrap();
    }
}

/// Snakemake 9.27 also records jobs whose outputs are all temporary, so a changed rule makes them
/// and the results after them again; a run that failed before those results leaves this to the next.
#[test]
fn notices_temporary_changes() {
    let first = "rule call:\n    input: 'x.bam'\n    output: 'x.vcf'\n    shell: 'unused'\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    params: depth=1\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    assert_eq!(ran_steps(folder.path(), first), ["map", "call"]);
    assert!(ran_steps(folder.path(), first).is_empty());
    let second = first.replace("depth=1", "depth=2");
    assert_eq!(ran_steps(folder.path(), &second), ["map", "call"]);
    assert!(ran_steps(folder.path(), &second).is_empty());
    let third = first.replace("depth=1", "depth=3");
    std::fs::write(folder.path().join("Snakefile"), &third).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let map = driver.start().unwrap().remove(0);
    let file = workflow_graph::OutputFile {
        path: map.outputs[0].clone(),
        location: folder.path().join("made-map").to_string_lossy().into(),
        ..Default::default()
    };
    let made = workflow_graph::Outcome {
        id: map.id,
        files: vec![file],
        ..Default::default()
    };
    let call = driver.complete(made).unwrap().remove(0);
    let failed = workflow_graph::Outcome {
        id: call.id,
        exit_code: 1,
        ..Default::default()
    };
    assert!(driver.complete(failed).unwrap().is_empty());
    assert!(driver.finish().is_err());
    drop(driver);
    assert_eq!(ran_steps(folder.path(), &third), ["map", "call"]);
}

/// Snakemake 9.27 leaves a job alone when only an `ancient()` input that is there is made again,
/// and runs it when that input was gone.
#[test]
fn spares_ancient_readers() {
    let snakefile = "rule last:\n    input: ancient('mid.txt')\n    output: 'final.txt'\n    shell: 'unused'\nrule mid:\n    input: 'raw.txt'\n    output: 'mid.txt'\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    for (name, hours) in [("final.txt", 3), ("mid.txt", 2), ("raw.txt", 1)] {
        std::fs::write(folder.path().join(name), name).unwrap();
        age(&folder.path().join(name), hours);
    }
    assert_eq!(ran_steps(folder.path(), snakefile), ["mid"]);
    std::fs::remove_file(folder.path().join("mid.txt")).unwrap();
    age(&folder.path().join("raw.txt"), 0);
    assert_eq!(ran_steps(folder.path(), snakefile), ["mid", "last"]);
}

/// A rule may read the old version of the file that it updates, which is no cycle: Snakemake 9.27
/// leaves `before_update()` inputs out of its check for one.
#[test]
fn updates_read_files() {
    let snakefile = "rule all:\n    input: 'all.txt'\nrule add:\n    input: 'new.txt', before_update('all.txt')\n    output: update('all.txt')\n    shell: 'unused'\n";
    let files = [("all.txt", 2), ("new.txt", 1)];
    assert_eq!(first_steps(snakefile, &files), ["add"]);
    let files = [("all.txt", 1), ("new.txt", 2)];
    assert!(first_steps(snakefile, &files).is_empty());
}

/// Writes the record of Snakemake for the output `a.txt`.
fn write_record(folder: &std::path::Path, record: serde_json::Value) -> std::path::PathBuf {
    let records = folder.join(".snakemake/metadata");
    std::fs::create_dir_all(&records).unwrap();
    // The name of `a.txt` in URL-safe Base64.
    let path = records.join("YS50eHQ=");
    std::fs::write(&path, record.to_string()).unwrap();
    path
}

/// Outputs that Snakemake 9.27 made have its records, whose params tell of a change as there: by
/// their Python texts, without those of functions that take files or resources of the job.
#[test]
fn compares_recorded_params() {
    let snakefile = "rule make:\n    input: 'in.txt'\n    output: 'a.txt'\n    params: 2, names=['a', \"it's\"], table={'b': 1.5, 'a': None}, kind=lambda wildcards: 'n', size=lambda wildcards, input: input.size\n    shell: 'unused'\n";
    let known = ["2", "['a', \"it's\"]", "{'b': 1.5, 'a': None}", "'n'"];
    let older: Vec<_> = known.iter().map(|text| text.replace('2', "3")).collect();
    let unknown = snakefile.replace("kind=lambda wildcards: 'n'", "kind=lambda wildcards: {'n'}");
    for (text, version, params, profile, runs) in [
        (snakefile, 6, serde_json::json!(known), "", false),
        (snakefile, 6, serde_json::json!(older), "", true),
        (snakefile, 5, serde_json::json!(older), "", false),
        (snakefile, 6, serde_json::json!(older), "code", false),
        (snakefile, 6, serde_json::json!(older), "params", true),
        (snakefile, 6, serde_json::Value::Null, "", false),
        // uwe knows no reliable text of a set, whose order changes between runs of Python.
        (&unknown, 6, serde_json::json!(older), "", false),
    ] {
        let folder = tempfile::tempdir().unwrap();
        for (name, hours) in [("in.txt", 2), ("a.txt", 1)] {
            std::fs::write(folder.path().join(name), name).unwrap();
            age(&folder.path().join(name), hours);
        }
        let record =
            serde_json::json!({"record_format_version": version, "params": params.clone()});
        write_record(folder.path(), record);
        if !profile.is_empty() {
            let path = folder.path().join("profiles/default");
            std::fs::create_dir_all(&path).unwrap();
            let settings = format!("rerun-triggers: [{profile}]\n");
            std::fs::write(path.join("config.yaml"), settings).unwrap();
        }
        let steps = ran_steps(folder.path(), text);
        assert_eq!(
            steps.len(),
            usize::from(runs),
            "{version} {params} {profile}"
        );
    }
}

/// Once uwe made an output again, the record of Snakemake for it is no longer true: its input
/// checksum must not hide that the input went back to the old content since.
#[test]
fn drops_outdated_records() {
    // SHA-256 of "first".
    let digest = "a7937b64b8caa58f03721bb6bacf5c78cb235febe0e70b1b84cd99541461a08e";
    let snakefile = "rule make:\n    input: 'in.txt'\n    output: 'a.txt'\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    let write = |text: &str, minutes: u64| {
        std::fs::write(folder.path().join("in.txt"), text).unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(folder.path().join("in.txt"));
        let time = SystemTime::now() + Duration::from_secs(minutes * 60);
        file.unwrap().set_modified(time).unwrap();
    };
    std::fs::write(folder.path().join("a.txt"), "made of first").unwrap();
    let record = serde_json::json!({"input_checksums": {"in.txt": digest}});
    let record = write_record(folder.path(), record);
    write("first", 5);
    assert!(ran_steps(folder.path(), snakefile).is_empty());
    assert!(record.exists());
    write("second", 10);
    assert_eq!(ran_steps(folder.path(), snakefile), ["make"]);
    write("first", 15);
    assert_eq!(ran_steps(folder.path(), snakefile), ["make"]);
}

/// Delivering a log or benchmark beside a temporary output must not publish the temporary
/// output's signature before the run ends well.
#[test]
fn delays_temporary_records() {
    for extra in ["log: 'map.log'", "benchmark: 'map.tsv'"] {
        let first = format!(
            "rule call:\n    input: 'x.bam'\n    output: 'x.vcf'\n    shell: 'unused'\nrule map:\n    input: 'raw.txt'\n    output: temp('x.bam')\n    {extra}\n    params: depth=1\n    shell: 'unused'\n"
        );
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
        assert_eq!(ran_steps(folder.path(), &first), ["map", "call"], "{extra}");
        let second = first.replace("depth=1", "depth=2");
        std::fs::write(folder.path().join("Snakefile"), &second).unwrap();
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let map = driver.start().unwrap().remove(0);
        let file = workflow_graph::OutputFile {
            path: "x.bam".into(),
            location: folder.path().join("made-map").to_string_lossy().into(),
            ..Default::default()
        };
        let made = workflow_graph::Outcome {
            id: map.id,
            files: vec![file],
            ..Default::default()
        };
        let call = driver.complete(made).unwrap().remove(0);
        let deliveries = driver.deliveries();
        assert!(!deliveries.is_empty(), "{extra}");
        for delivery in deliveries {
            driver.delivered(&delivery).unwrap();
        }
        let failed = workflow_graph::Outcome {
            id: call.id,
            exit_code: 1,
            ..Default::default()
        };
        assert!(driver.complete(failed).unwrap().is_empty(), "{extra}");
        assert!(driver.finish().is_err(), "{extra}");
        drop(driver);
        assert_eq!(
            ran_steps(folder.path(), &second),
            ["map", "call"],
            "{extra}"
        );
    }
}

/// Without a shared folder, a stale local file of a temporary output is removed at the good end
/// of the run that remade it, so asking for its rule later does not keep the old file.
#[test]
fn drops_stale_temporary() {
    let first = "rule finish:\n    input: 'tmp'\n    output: 'final.txt'\n    shell: 'unused'\nrule prep:\n    input: 'raw.txt'\n    output: temp('tmp')\n    params: version=1\n    shell: 'unused'\nrule other:\n    output: temp('other.tmp')\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    std::fs::write(folder.path().join("other.tmp"), "keep").unwrap();
    let run = |targets: &[&str], snakefile: &str, text: &str| {
        std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
        let launch = Launch {
            target: folder.path().into(),
            targets: targets.iter().map(|name| (*name).into()).collect(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let mut steps = Vec::new();
        let mut tasks = driver.start().unwrap();
        while let Some(task) = tasks.pop() {
            let made = folder.path().join(format!("made-{}", task.step));
            std::fs::write(&made, text).unwrap();
            let file = workflow_graph::OutputFile {
                path: task.outputs[0].clone(),
                location: made.to_string_lossy().into_owned(),
                ..Default::default()
            };
            let outcome = workflow_graph::Outcome {
                id: task.id,
                files: vec![file],
                ..Default::default()
            };
            tasks.extend(driver.complete(outcome).unwrap());
            for delivery in driver.deliveries() {
                workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
                driver.delivered(&delivery).unwrap();
            }
            steps.push(task.step);
        }
        driver.finish().unwrap();
        steps
    };
    assert_eq!(run(&["prep"], first, "v1"), ["prep"]);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("tmp")).unwrap(),
        "v1"
    );
    let second = first.replace("version=1", "version=2");
    assert_eq!(run(&["finish"], &second, "v2"), ["prep", "finish"]);
    assert!(!folder.path().join("tmp").exists());
    assert_eq!(
        std::fs::read_to_string(folder.path().join("other.tmp")).unwrap(),
        "keep"
    );
    assert_eq!(run(&["prep"], &second, "v2"), ["prep"]);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("tmp")).unwrap(),
        "v2"
    );
    let third = first.replace("version=1", "version=3");
    let profile = folder.path().join("profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "notemp: true\n").unwrap();
    assert_eq!(run(&["finish"], &third, "v3"), ["prep", "finish"]);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("tmp")).unwrap(),
        "v3"
    );
}

/// A plain-file `temp("tmp")` output must not delete a non-empty folder of that name on disk.
#[test]
fn keeps_user_folder() {
    let snakefile = "rule finish:\n    input: 'tmp'\n    output: 'final.txt'\n    shell: 'unused'\nrule prep:\n    input: 'raw.txt'\n    output: temp('tmp')\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    std::fs::create_dir(folder.path().join("tmp")).unwrap();
    std::fs::write(folder.path().join("tmp/keep.txt"), "user").unwrap();
    age(&folder.path().join("tmp"), 2);
    assert_eq!(ran_steps(folder.path(), snakefile), ["prep", "finish"]);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("tmp/keep.txt")).unwrap(),
        "user"
    );
}

/// A stale local file of a temporary output is still removed when a checkpoint's second plan
/// marks its producer unnecessary.
#[test]
fn drops_checkpoint_stale() {
    let first = "def chosen(wildcards):\n    return open(checkpoints.pick.get().output[0]).read().strip()\nrule finish:\n    input: chosen\n    output: 'final.txt'\n    shell: 'unused'\ncheckpoint pick:\n    input: 'tmp'\n    output: 'choice.txt'\n    shell: 'unused'\nrule prep:\n    input: 'raw.txt'\n    output: temp('tmp')\n    params: version=1\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    std::fs::write(folder.path().join("other.txt"), "other").unwrap();
    let run = |targets: &[&str], snakefile: &str, prep_text: &str| {
        std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
        let launch = Launch {
            target: folder.path().into(),
            targets: targets.iter().map(|name| (*name).into()).collect(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let mut steps = Vec::new();
        let mut tasks = driver.start().unwrap();
        while let Some(task) = tasks.pop() {
            let made = folder.path().join(format!("made-{}", task.step));
            let text = match task.step.as_str() {
                "pick" => "other.txt\n",
                "prep" => prep_text,
                _ => "done",
            };
            std::fs::write(&made, text).unwrap();
            let file = workflow_graph::OutputFile {
                path: task.outputs[0].clone(),
                location: made.to_string_lossy().into_owned(),
                ..Default::default()
            };
            let outcome = workflow_graph::Outcome {
                id: task.id,
                files: vec![file],
                ..Default::default()
            };
            tasks.extend(driver.complete(outcome).unwrap());
            for delivery in driver.deliveries() {
                workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
                driver.delivered(&delivery).unwrap();
            }
            steps.push(task.step);
        }
        driver.finish().unwrap();
        steps
    };
    assert_eq!(run(&["prep"], first, "v1"), ["prep"]);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("tmp")).unwrap(),
        "v1"
    );
    let second = first.replace("version=1", "version=2");
    assert_eq!(run(&["finish"], &second, "v2"), ["prep", "pick", "finish"]);
    assert!(!folder.path().join("tmp").exists());
    assert_eq!(run(&["prep"], &second, "v2"), ["prep"]);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("tmp")).unwrap(),
        "v2"
    );
}

/// A temporary output that a checkpoint later selects as a target is delivered at finish.
#[test]
fn delivers_checkpoint_temp() {
    let snakefile = "def chosen(wildcards):\n    return open(checkpoints.pick.get().output[0]).read().strip()\nrule all:\n    input: 'mid.txt', chosen\nrule prep:\n    input: 'raw.txt'\n    output: temp('tmp')\n    shell: 'unused'\nrule mid:\n    input: 'tmp'\n    output: 'mid.txt'\n    shell: 'unused'\ncheckpoint pick:\n    input: 'mid.txt'\n    output: 'choice.txt'\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut tasks = driver.start().unwrap();
    while let Some(task) = tasks.pop() {
        let mut files = Vec::new();
        for output in &task.outputs {
            let made = folder.path().join(format!("made-{}", task.step));
            let text = match task.step.as_str() {
                "pick" => "tmp\n",
                "prep" => "fresh",
                _ => "mid",
            };
            std::fs::write(&made, text).unwrap();
            files.push(workflow_graph::OutputFile {
                path: output.clone(),
                location: made.to_string_lossy().into_owned(),
                ..Default::default()
            });
        }
        let outcome = workflow_graph::Outcome {
            id: task.id,
            files,
            ..Default::default()
        };
        tasks.extend(driver.complete(outcome).unwrap());
        for delivery in driver.deliveries() {
            workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
            driver.delivered(&delivery).unwrap();
        }
    }
    driver.finish().unwrap();
    for delivery in driver.deliveries() {
        workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
        driver.delivered(&delivery).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(folder.path().join("tmp")).unwrap(),
        "fresh"
    );
    let marks = folder.path().join(".snakemake/uwe-incomplete");
    assert!(std::fs::read_dir(&marks).unwrap().next().is_none());
    let check = Launch {
        target: folder.path().into(),
        targets: vec!["prep".into()],
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    assert!(
        snakemake_runtime::driver(&check)
            .unwrap()
            .start()
            .unwrap()
            .is_empty()
    );
}

/// A checkpoint function that returns a relative path like `./tmp` matches `tmp` and keeps it.
#[test]
fn normalizes_checkpoint_inputs() {
    let snakefile = "def chosen(wildcards):\n    return open(checkpoints.pick.get().output[0]).read().strip()\nrule all:\n    input: 'mid.txt', chosen\nrule prep:\n    input: 'raw.txt'\n    output: temp('tmp')\n    shell: 'unused'\nrule mid:\n    input: 'tmp'\n    output: 'mid.txt'\n    shell: 'unused'\ncheckpoint pick:\n    input: 'mid.txt'\n    output: 'choice.txt'\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut tasks = driver.start().unwrap();
    while let Some(task) = tasks.pop() {
        let mut files = Vec::new();
        for output in &task.outputs {
            let made = folder.path().join(format!("made-{}", task.step));
            let text = match task.step.as_str() {
                "pick" => "./tmp\n",
                "prep" => "fresh",
                _ => "mid",
            };
            std::fs::write(&made, text).unwrap();
            files.push(workflow_graph::OutputFile {
                path: output.clone(),
                location: made.to_string_lossy().into_owned(),
                ..Default::default()
            });
        }
        let outcome = workflow_graph::Outcome {
            id: task.id,
            files,
            ..Default::default()
        };
        tasks.extend(driver.complete(outcome).unwrap());
        for delivery in driver.deliveries() {
            workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
            driver.delivered(&delivery).unwrap();
        }
    }
    driver.finish().unwrap();
    for delivery in driver.deliveries() {
        workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
        driver.delivered(&delivery).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(folder.path().join("tmp")).unwrap(),
        "fresh"
    );
}

/// An old incomplete marker on a temporary output is cleared after a good run, so the next run
/// does nothing.
#[test]
fn clears_temp_incomplete() {
    let snakefile = "rule finish:\n    input: 'tmp'\n    output: 'final.txt'\n    shell: 'unused'\nrule prep:\n    input: 'raw.txt'\n    output: temp('tmp')\n    shell: 'unused'\n";
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("raw.txt"), "raw").unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        targets: vec!["prep".into()],
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let task = driver.start().unwrap().remove(0);
    let made = folder.path().join("made-prep");
    std::fs::write(&made, "half").unwrap();
    let outcome = workflow_graph::Outcome {
        id: task.id,
        files: vec![workflow_graph::OutputFile {
            path: task.outputs[0].clone(),
            location: made.to_string_lossy().into_owned(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(driver.complete(outcome).unwrap().is_empty());
    for delivery in driver.deliveries() {
        workflow_graph::Files::deliver(&workflow_graph::LocalFiles, &delivery).unwrap();
    }
    drop(driver);
    let marks = folder.path().join(".snakemake/uwe-incomplete");
    assert!(
        std::fs::read_dir(&marks).unwrap().next().is_some(),
        "incomplete marker exists before rerun"
    );
    assert_eq!(ran_steps(folder.path(), snakefile), ["prep", "finish"]);
    assert!(
        std::fs::read_dir(&marks).unwrap().next().is_none(),
        "incomplete marker cleared"
    );
    assert!(ran_steps(folder.path(), snakefile).is_empty());
}

/// A checkpoint whose output has an incomplete marker is not finished, so a resumed run makes
/// it again instead of reading its half-written output.
#[test]
fn reruns_incomplete_checkpoints() {
    use workflow_graph::{Files, LocalFiles, Outcome, OutputFile};

    let snakefile = r#"
def selected(wildcards):
    with open(checkpoints.pick.get().output[0]) as manifest:
        return manifest.read().strip() + ".txt"
rule aggregate:
    input: selected
    output: "aggregate.txt"
    shell: "cat {input} > {output}"
checkpoint pick:
    input: "source.txt"
    output: "selection.txt"
    shell: "cp {input} {output}"
"#;
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    std::fs::write(folder.path().join("source.txt"), "A").unwrap();
    std::fs::write(folder.path().join("A.txt"), "good\n").unwrap();
    let launch = Launch {
        target: folder.path().to_owned(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut first = snakemake_runtime::driver(&launch).unwrap();
    let task = first.start().unwrap().remove(0);
    assert_eq!(task.step, "pick");
    let made = folder.path().join("made-half");
    std::fs::write(&made, "BAD").unwrap();
    let outcome = Outcome {
        id: task.id,
        files: vec![OutputFile {
            path: task.outputs[0].clone(),
            location: made.to_string_lossy().into_owned(),
            ..OutputFile::default()
        }],
        ..Outcome::default()
    };
    let _ = first.complete(outcome);
    for delivery in first.deliveries() {
        LocalFiles.deliver(&delivery).unwrap();
    }
    drop(first);
    // The resumed run must plan the checkpoint again without reading the half-written file.
    let mut second = snakemake_runtime::driver(&launch).unwrap();
    let tasks = second
        .start()
        .expect("resumed run plans incomplete checkpoint again");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "pick");
    let fresh = folder.path().join("made-fresh");
    std::fs::write(&fresh, "A").unwrap();
    let next = second
        .complete(Outcome {
            id: tasks[0].id,
            files: vec![OutputFile {
                path: tasks[0].outputs[0].clone(),
                location: fresh.to_string_lossy().into_owned(),
                ..OutputFile::default()
            }],
            ..Outcome::default()
        })
        .unwrap();
    for delivery in second.deliveries() {
        LocalFiles.deliver(&delivery).unwrap();
        second.delivered(&delivery).unwrap();
    }
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].step, "aggregate");
    assert!(next[0].inputs.iter().any(|input| input.path == "A.txt"));
    drop(second);

    // A Snakemake incomplete marker blocks by default and reruns with rerun-incomplete.
    let marker = folder
        .path()
        .join(".snakemake/incomplete/c2VsZWN0aW9uLnR4dA==");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(folder.path().join("selection.txt"), "BAD").unwrap();
    std::fs::write(&marker, r#"{"external_jobid": null}"#).unwrap();
    let error = snakemake_runtime::driver(&launch)
        .unwrap()
        .start()
        .unwrap_err();
    assert!(
        error.to_string().contains("IncompleteFilesException"),
        "unexpected error: {error}"
    );
    let profile = folder.path().join("profile");
    std::fs::create_dir(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "rerun-incomplete: true\n").unwrap();
    let rerun = Launch {
        profiles: vec![profile.to_string_lossy().into_owned()],
        ..launch
    };
    let tasks = snakemake_runtime::driver(&rerun)
        .unwrap()
        .start()
        .expect("rerun-incomplete plans checkpoint again");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "pick");
}

/// Snakemake's mark of an unfinished file says nothing once the file is gone, so the mark of a
/// removed temporary file does not keep a finished checkpoint from its reader.
#[test]
fn ignores_stale_marks() {
    let snakefile = r#"
def selected(wildcards):
    with open(checkpoints.pick.get().output[0]) as manifest:
        return manifest.read().strip() + ".txt"
rule aggregate:
    input: selected
    output: "aggregate.txt"
    shell: "cat {input} > {output}"
checkpoint pick:
    input: "up.txt"
    output: "selection.txt"
    shell: "cp {input} {output}"
rule up:
    output: temp("up.txt")
    shell: "echo A > {output}"
"#;
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    std::fs::write(folder.path().join("selection.txt"), "A").unwrap();
    std::fs::write(folder.path().join("A.txt"), "good\n").unwrap();
    let marks = folder.path().join(".snakemake/incomplete");
    std::fs::create_dir_all(&marks).unwrap();
    std::fs::write(marks.join("dXAudHh0"), r#"{"external_jobid": null}"#).unwrap();
    let launch = Launch {
        target: folder.path().to_owned(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    let steps: Vec<_> = tasks.iter().map(|task| task.step.as_str()).collect();
    assert_eq!(steps, ["aggregate"]);
    assert!(tasks[0].inputs.iter().any(|input| input.path == "A.txt"));
}

/// The parameters of a job read the benchmark that the job before it just made, not the one of
/// an earlier run, also when the files are delivered only later.
#[test]
fn reads_fresh_benchmark() {
    use workflow_graph::{Outcome, OutputFile};

    let snakefile = r#"
rule read:
    input: "out.txt", "times.tsv"
    output: "final.txt"
    params: seen=lambda wildcards, input: open(input[1]).read().splitlines()[-1]
    shell: "echo '{params.seen}'"
rule make:
    output: "out.txt"
    benchmark: "times.tsv"
    shell: "unused"
"#;
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    std::fs::write(folder.path().join("times.tsv"), "s\told\n99.00\tstale\n").unwrap();
    let launch = Launch {
        target: folder.path().to_owned(),
        scratch: folder.path().join("scratch"),
        forceall: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let task = driver.start().unwrap().remove(0);
    assert_eq!(task.step, "make");
    let made = folder.path().join("made");
    std::fs::write(&made, "new").unwrap();
    let started = std::time::SystemTime::UNIX_EPOCH;
    let next = driver
        .complete(Outcome {
            id: task.id,
            files: vec![OutputFile {
                path: task.outputs[0].clone(),
                location: made.to_string_lossy().into_owned(),
                ..OutputFile::default()
            }],
            started: Some(started),
            ended: Some(started + std::time::Duration::from_secs(2)),
            ..Outcome::default()
        })
        .unwrap();
    let command = next[0].command.join(" ");
    assert_eq!(next[0].step, "read");
    assert!(command.contains("2.00\t"), "{command}");
    assert!(!command.contains("stale"), "{command}");
}
