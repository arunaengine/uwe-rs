//! Connected same-image group jobs share one task, order their commands, and retry together.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use workflow_graph::{Launch, Outcome, Simulator, execute};

const WORKFLOW: &str = r#"
rule all:
    input: 'a.end', 'b.end'
rule first:
    output: '{sample}.start'
    group: 'work'
    container: 'debian:stable-slim'
    shell: 'echo {wildcards.sample} > {output}'
rule last:
    input: '{sample}.start'
    output: '{sample}.end'
    group: lambda wildcards: 'work'
    container: 'debian:stable-slim'
    retries: 1
    shell: 'cat {input} > {output}'
"#;

#[test]
fn groups_connected_jobs() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), WORKFLOW).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut executor = Simulator::new(folder.path().join("made"));
    let run = execute("group", driver.as_mut(), &mut executor);
    assert!(run.error.is_none(), "{:?}", run.error);
    assert_eq!(run.graph.nodes.len(), 3);
    for node in &run.graph.nodes[..2] {
        assert_eq!(node.task.outputs.len(), 2);
        assert!(
            node.task
                .inputs
                .iter()
                .all(|input| !input.path.ends_with(".start"))
        );
        let script = node.task.script.as_ref().unwrap();
        assert!(script.find("echo").unwrap() < script.find("cat").unwrap());
    }
}

#[test]
fn splits_different_images() {
    let folder = tempfile::tempdir().unwrap();
    let workflow = WORKFLOW.replacen("container: 'debian:stable-slim'", "container: 'other'", 1);
    std::fs::write(folder.path().join("Snakefile"), workflow).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut executor = Simulator::new(folder.path().join("made"));
    let run = execute("group", driver.as_mut(), &mut executor);
    assert!(run.error.is_none(), "{:?}", run.error);
    assert_eq!(run.graph.nodes.len(), 5);
}

#[test]
fn retries_whole_group() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), WORKFLOW).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let first = driver.start().unwrap();
    assert_eq!(first.len(), 2);
    let again = driver
        .complete(Outcome {
            id: first[0].id,
            attempt: 1,
            exit_code: 1,
            ..Outcome::default()
        })
        .unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].id, first[0].id);
    assert_eq!(again[0].outputs, first[0].outputs);
    assert_eq!(again[0].reuse, workflow_graph::Reuse::Denied);
}

#[test]
fn waits_external_inputs() {
    let folder = tempfile::tempdir().unwrap();
    let workflow = WORKFLOW.replace(
        "input: '{sample}.start'",
        "input: '{sample}.start', 'outside'",
    );
    std::fs::write(
        folder.path().join("Snakefile"),
        format!("{workflow}\nrule external:\n    output: 'outside'\n    shell: 'touch outside'\n"),
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let first = driver.start().unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].step, "external");
    let groups = driver
        .complete(Outcome {
            id: first[0].id,
            ..Outcome::default()
        })
        .unwrap();
    assert_eq!(groups.len(), 2);
}

#[test]
fn accepts_numeric_ids() {
    for (first, last, count) in [
        ("0", "0", 3),
        ("0", "False", 3),
        ("0", "'0'", 5),
        ("'{sample}'", "'{sample}'", 5),
    ] {
        let folder = tempfile::tempdir().unwrap();
        let workflow = WORKFLOW
            .replace("group: 'work'", &format!("group: {first}"))
            .replace(
                "group: lambda wildcards: 'work'",
                &format!("group: lambda wildcards: {last}"),
            );
        std::fs::write(folder.path().join("Snakefile"), workflow).unwrap();
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let mut executor = Simulator::new(folder.path().join("made"));
        let run = execute("group", driver.as_mut(), &mut executor);
        assert!(run.error.is_none(), "{:?}", run.error);
        assert_eq!(run.graph.nodes.len(), count, "{first} and {last}");
    }
}

#[test]
fn rejects_component_cycle() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), "rule all:\n    input: 'end'\nrule first:\n    output: 'start'\n    group: 'work'\n    shell: 'touch {output}'\nrule outside:\n    input: 'start'\n    output: 'outside'\n    shell: 'touch {output}'\nrule last:\n    input: 'start', 'outside'\n    output: 'end'\n    group: 'work'\n    shell: 'touch {output}'\n").unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let error = snakemake_runtime::driver(&launch)
        .unwrap()
        .start()
        .unwrap_err();
    assert!(!error.unsupported, "{error}");
    assert!(error.to_string().contains("leave and re-enter"), "{error}");
}

#[test]
fn separates_group_scripts() {
    let folder = tempfile::tempdir().unwrap();
    for name in ["first", "last"] {
        let script = folder.path().join(name);
        std::fs::create_dir(&script).unwrap();
        std::fs::write(script.join("wrapper.py"), format!("print('{name}')\n")).unwrap();
    }
    let workflow = WORKFLOW
        .replace(
            "shell: 'echo {wildcards.sample} > {output}'",
            "script: 'first/wrapper.py'",
        )
        .replace(
            "shell: 'cat {input} > {output}'",
            "script: 'last/wrapper.py'",
        );
    std::fs::write(folder.path().join("Snakefile"), workflow).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let groups = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    assert_eq!(groups.len(), 2);
    for task in groups {
        let scripts: Vec<_> = task
            .inputs
            .iter()
            .filter(|input| input.path.starts_with(".snakemake/scripts/"))
            .collect();
        assert_eq!(scripts.len(), 2);
        assert_ne!(scripts[0].path, scripts[1].path);
        for script in scripts {
            assert!(task.command[2].contains(&script.path));
        }
    }
}

#[test]
fn groups_after_checkpoint() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule all:
    input: 'last'
rule seed:
    output: 'seed'
    group: 'work'
    shell: 'touch {output}'
checkpoint middle:
    input: 'seed'
    output: 'middle'
    shell: 'touch {output}'
def after(wildcards):
    return checkpoints.middle.get().output[0]
rule last:
    input: after, 'seed'
    output: 'last'
    group: 'work'
    shell: 'touch {output}'
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        forceall: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut executor = Simulator::new(folder.path().join("made"));
    let run = execute("group", driver.as_mut(), &mut executor);
    assert!(run.error.is_none(), "{:?}", run.error);
    assert_eq!(run.graph.nodes.len(), 4);
}

/// As in Snakemake's test_group_parallel, the jobs of a group that do not wait for each other
/// run at once, so that one sees the file that the other writes meanwhile.
#[test]
fn runs_members_together() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule all:
    input: 'foo.txt', 'bar.txt'
    group: 'g1'
rule a:
    output: 'bar.txt'
    group: 'g1'
    threads: 2
    shell: 'sleep 5; test -e b.txt; touch {output}'
rule b:
    output: 'foo.txt'
    group: 'g1'
    shell: 'touch b.txt; sleep 10; rm b.txt; touch {output}'
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task.command[0], "bash");
    let script = task.script.as_deref().unwrap();
    assert_eq!(script.matches(") &\n").count(), 3, "{script}");
    for line in script.lines().filter(|line| line.contains("b.txt")) {
        assert!(!line.contains("while"), "{line}");
    }
    assert_eq!(task.resources.cpus, Some(3.0));
}

/// A local run of Snakemake 9.27 runs the jobs of a group one by one and removes a temporary
/// file once the next job of the group read it (test_group_temp).
#[test]
fn separates_local_groups() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), WORKFLOW).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        local: true,
        ..Default::default()
    };
    let mut driver =
        snakemake_runtime::driver_with_options(&launch, Default::default(), options).unwrap();
    let mut executor = Simulator::new(folder.path().join("made"));
    let run = execute("group", driver.as_mut(), &mut executor);
    assert!(run.error.is_none(), "{:?}", run.error);
    assert_eq!(run.graph.nodes.len(), 5, "a task of each job");
}

/// A member of a group that reads the folder of another one starts after it, also when the task
/// writes the folder with a slash at its end and the reader without.
#[test]
fn waits_for_folders() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule count:
    input: 'parts'
    output: 'count.txt'
    group: 'work'
    shell: 'ls {input} > {output}'
rule split:
    output: directory('parts')
    group: 'work'
    shell: 'mkdir {output}'
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    assert_eq!(tasks.len(), 1);
    let script = tasks[0].script.as_deref().unwrap();
    let mut lines = script.lines();
    let reader = lines.find(|line| line.contains("ls parts")).unwrap();
    assert!(reader.contains("while [ ! -f"), "{script}");
}

/// A grouped job reading `before_update("d")` does not wait for the grouped job that updates `d`.
#[test]
fn skips_before_wait() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::create_dir(folder.path().join("d")).unwrap();
    std::fs::write(folder.path().join("d/old"), "old").unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule all:
    input: 'd', 'stamp'
rule read_old:
    input: before_update('d')
    output: 'stamp'
    group: 'work'
    shell: 'ls {input} > {output}'
rule write_new:
    input: 'stamp'
    output: update(directory('d'))
    group: 'work'
    shell: 'cp {input} {output}/new'
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
    assert_eq!(tasks.len(), 1);
    let script = tasks[0].script.as_deref().unwrap();
    let reader = script
        .lines()
        .find(|line| line.contains("ls d"))
        .expect("reader line");
    let writer = script
        .lines()
        .find(|line| line.contains("cp stamp"))
        .expect("writer line");
    assert!(!reader.contains("while [ ! -f"), "{script}");
    assert!(writer.contains("while [ ! -f"), "{script}");
}

/// A group job runs as one task, whose jobs uwe does not measure several times.
#[test]
fn refuses_repeated_benchmarks() {
    let folder = tempfile::tempdir().unwrap();
    let workflow = WORKFLOW.replacen(
        "    group: 'work'\n",
        "    group: 'work'\n    benchmark: repeat('{sample}.tsv', 3)\n",
        1,
    );
    std::fs::write(folder.path().join("Snakefile"), workflow).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let started = snakemake_runtime::driver(&launch).unwrap().start();
    let error = started.unwrap_err();
    assert!(error.unsupported, "{error}");
    assert!(error.message.contains("repeat()"), "{error}");
}

/// As in Snakemake 9.27's test_groupid_expand_cluster, remote groups get the UUID5 of their
/// last job, while local runs still pass `local`.
#[test]
fn assigns_remote_groupids() {
    let snakefile = r#"
rule all:
    input: expand("bar{i}.txt", i=range(3))
rule grouplocal:
    output: "foo.{groupid}.txt"
    group: "foo"
    shell: "echo {wildcards.groupid} > {output}"
def get_input(wildcards, groupid):
    return f"foo.{groupid}.txt"
rule consumer:
    input: get_input
    output: "bar{i}.txt"
    group: "foo"
    shell: "cp {input} {output}"
"#;
    let expected = [
        "foo.5792af91-9d58-5430-a941-2d29860112e7.txt",
        "foo.e1a9b7a0-f48e-568a-bc42-d6c2078055be.txt",
        "foo.412c59b9-e2fc-51ea-9a84-d055fb244f80.txt",
    ];
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut executor = Simulator::new(folder.path().join("made"));
    let run = execute("group", driver.as_mut(), &mut executor);
    assert!(run.error.is_none(), "{:?}", run.error);
    assert_eq!(run.graph.nodes.len(), 4, "3 remote groups plus all");
    for (node, file) in run.graph.nodes[..3].iter().zip(expected) {
        assert!(
            node.task.outputs.iter().any(|output| output == file),
            "expected {file} in {:?}",
            node.task.outputs
        );
    }

    // With group-components: foo=2, the first two consumers share the second one's UUID5.
    let profile = folder.path().join("profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "group-components: [foo=2]\n").unwrap();
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut executor = Simulator::new(folder.path().join("made-joined"));
    let run = execute("group", driver.as_mut(), &mut executor);
    assert!(run.error.is_none(), "{:?}", run.error);
    let outputs: Vec<&str> = run
        .graph
        .nodes
        .iter()
        .flat_map(|node| node.task.outputs.iter().map(String::as_str))
        .collect();
    assert!(!outputs.contains(&expected[0]), "{outputs:?}");
    assert!(outputs.contains(&expected[1]), "{outputs:?}");
    assert!(outputs.contains(&expected[2]), "{outputs:?}");

    // Local runs pass `local` and form no group jobs.
    let options = snakemake_runtime::RunSettings {
        local: true,
        ..Default::default()
    };
    let mut driver =
        snakemake_runtime::driver_with_options(&launch, Default::default(), options).unwrap();
    let mut executor = Simulator::new(folder.path().join("made-local"));
    let run = execute("group", driver.as_mut(), &mut executor);
    assert!(run.error.is_none(), "{:?}", run.error);
    assert!(
        run.graph
            .nodes
            .iter()
            .any(|node| node.task.outputs.iter().any(|o| o == "foo.local.txt")),
        "local run passes groupid=local"
    );
}

/// A job without a group gets `local` in a remote run too, so it never runs without the input
/// files that its function names, and a finished one runs again when they changed.
#[test]
fn passes_local_ungrouped() {
    let snakefile = r#"
rule consumer:
    input: lambda wildcards, groupid: f"foo.{groupid}.txt"
    output: "bar.txt"
    shell: "cp {input} {output}"
rule producer:
    output: "foo.{groupid}.txt"
    shell: "echo {wildcards.groupid} > {output}"
"#;
    for finished in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
        if finished {
            let output = std::fs::File::create(folder.path().join("bar.txt")).unwrap();
            let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(50);
            output.set_modified(old).unwrap();
            std::fs::write(folder.path().join("foo.local.txt"), "newer").unwrap();
        }
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let tasks = driver.start().unwrap();
        assert_eq!(tasks.len(), 1, "output there: {finished}");
        match finished {
            false => assert_eq!(tasks[0].outputs, ["foo.local.txt"]),
            true => assert!(
                (tasks[0].inputs.iter()).any(|input| input.path == "foo.local.txt"),
                "{:?}",
                tasks[0].inputs
            ),
        }
    }
}

/// A finished remote run is still finished when it is asked again, also after a part of it ran
/// once more: its jobs keep the id of their whole group, so their input files are the same.
#[test]
fn keeps_finished_groupids() {
    use workflow_graph::{Files, LocalFiles, Outcome, OutputFile};

    let snakefile = r#"
rule all:
    input: expand("bar{i}.txt", i=range(3))
rule grouplocal:
    output: "foo.{groupid}.txt"
    group: "foo"
    shell: "echo {wildcards.groupid} > {output}"
rule consumer:
    input: lambda wildcards, groupid: f"foo.{groupid}.txt"
    output: "bar{i}.txt"
    group: "foo"
    shell: "cp {input} {output}"
"#;
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    // The first two consumers share one id.
    let profile = folder.path().join("profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "group-components: [foo=2]\n").unwrap();
    for (removed, count) in [(None, 1), (Some("bar0.txt"), 1), (None, 0)] {
        if let Some(removed) = removed {
            std::fs::remove_file(folder.path().join(removed)).unwrap();
        }
        assert_eq!(
            run_groups(folder.path(), &launch),
            count,
            "without {removed:?}"
        );
    }

    /// Runs the workflow and answers how many tasks made files.
    fn run_groups(folder: &std::path::Path, launch: &Launch) -> usize {
        let mut driver = snakemake_runtime::driver(launch).unwrap();
        let mut tasks = driver.start().unwrap();
        let mut count = 0;
        while let Some(task) = tasks.pop() {
            count += usize::from(!task.outputs.is_empty());
            let files = (task.outputs.iter().enumerate())
                .map(|(index, output)| {
                    let made = folder.join(format!("made-{}-{index}", task.id));
                    std::fs::write(&made, output).unwrap();
                    OutputFile {
                        path: output.clone(),
                        location: made.to_string_lossy().into_owned(),
                        ..OutputFile::default()
                    }
                })
                .collect();
            let outcome = Outcome {
                id: task.id,
                files,
                ..Outcome::default()
            };
            tasks.extend(driver.complete(outcome).unwrap());
            for delivery in driver.deliveries() {
                LocalFiles.deliver(&delivery).unwrap();
                driver.delivered(&delivery).unwrap();
            }
        }
        driver.finish().unwrap();
        count
    }
}
