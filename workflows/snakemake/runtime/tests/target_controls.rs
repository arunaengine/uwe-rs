//! Target controls select jobs and forced jobs bypass task caches and resume history.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use workflow_graph::{Engine, Event, Launch, Observer, Reuse, Simulator};

#[derive(Default)]
struct Delivered(Vec<String>);

impl Observer for Delivered {
    fn event(&mut self, event: Event<'_>) {
        if let Event::Delivered { delivery } = event {
            self.0.push(delivery.target.clone());
        }
    }
}

const WORKFLOW: &str = r#"
rule all:
    input: "b.x", "b.y", "side"
rule seed:
    output: "a.{sample}"
    shell: "touch {output}"
rule branch:
    input: "a.{sample}"
    output: "b.{sample}"
    shell: "cp {input} {output}"
rule side:
    output: "side"
    shell: "touch {output}"
"#;

#[test]
fn accepts_finite_chains() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule count:
    input: lambda wildcards: [] if int(wildcards.n) == 12 else [str(int(wildcards.n) + 1) + ".txt"]
    output: "{n}.txt"
    shell: "touch {output}"
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        targets: vec!["1.txt".into()],
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let tasks = driver.start().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].outputs, ["12.txt"]);
}

#[test]
fn rejects_growing_chains() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule count:
    input: "{n}.gz"
    output: "{n}"
    shell: "true"
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        targets: vec!["a".into()],
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let error = driver.start().unwrap_err();
    assert!(error.message.contains("Cyclic dependency"), "{error}");
}

#[test]
fn advances_checkpoint_jobs() {
    use workflow_graph::{Outcome, OutputFile};
    for competing in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("Snakefile"),
            r#"
def chosen(wildcards):
    with open(checkpoints.pick.get().output[0]) as manifest:
        return manifest.read().strip()
rule all:
    input: "final", "slow"
rule finish:
    input: chosen
    output: "final"
    shell: "true"
checkpoint pick:
    output: "choice"
    shell: "true"
rule generate:
    output: "{sample}.txt"
    shell: "true"
rule slow:
    output: "slow"
    shell: "true"
"#,
        )
        .unwrap();
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let tasks = driver.start().unwrap();
        assert_eq!(tasks.len(), 2);
        let checkpoint = tasks.iter().find(|task| task.step == "pick").unwrap();
        let slow = tasks.iter().find(|task| task.step == "slow").unwrap();
        let mut rival = None;
        if competing {
            let other = Launch {
                targets: vec!["new.txt".into()],
                scratch: folder.path().join("rival"),
                ..launch.clone()
            };
            let mut other = snakemake_runtime::driver(&other).unwrap();
            assert_eq!(other.start().unwrap()[0].step, "generate");
            rival = Some(other);
        }
        let made = folder.path().join("made-choice");
        std::fs::write(&made, "new.txt").unwrap();
        let next = driver.complete(Outcome {
            id: checkpoint.id,
            files: vec![OutputFile {
                path: "choice".into(),
                location: made.to_string_lossy().into_owned(),
                ..OutputFile::default()
            }],
            ..Outcome::default()
        });
        if competing {
            assert!(next.unwrap_err().message.contains("LockException"));
        } else {
            let next = next.unwrap();
            assert_eq!(next.len(), 1, "the unrelated task remains outstanding");
            assert_eq!(next[0].step, "generate");
            assert_ne!(next[0].id, slow.id);
            let other = Launch {
                targets: vec!["new.txt".into()],
                scratch: folder.path().join("rival"),
                ..launch.clone()
            };
            let mut other = snakemake_runtime::driver(&other).unwrap();
            assert!(other.start().unwrap_err().message.contains("LockException"));
            let pending = driver
                .complete(Outcome {
                    id: slow.id,
                    exit_code: 1,
                    ..Outcome::default()
                })
                .unwrap();
            assert!(pending.is_empty());
        }
        drop(rival);
    }
}

#[test]
fn bypasses_forced_reuse() {
    for forceall in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("Snakefile"),
            WORKFLOW.replace("\"b.{sample}\"", "temp(\"b.{sample}\")"),
        )
        .unwrap();
        for output in ["a.x", "a.y", "b.x", "b.y", "side"] {
            std::fs::write(folder.path().join(output), "current").unwrap();
        }
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            until: vec!["./b.x".into()],
            forcerun: vec!["unused/../b.x".into()],
            forceall,
            simulated: true,
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let mut executor = Simulator::new(folder.path().join("simulator"));
        let mut delivered = Delivered::default();
        let result = Engine::new(&mut executor)
            .observer(&mut delivered)
            .run("test", driver.as_mut());
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.graph.nodes.len(), if forceall { 2 } else { 1 });
        assert!(
            result
                .graph
                .nodes
                .iter()
                .all(|node| node.task.reuse == Reuse::Denied)
        );
        assert!(delivered.0.iter().any(|target| target.ends_with("b.x")));
    }
}

#[test]
fn replans_forced_checkpoints() {
    use workflow_graph::{Outcome, OutputFile};
    for until in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("Snakefile"),
            r#"
def selected(wildcards):
    with open(checkpoints.pick.get().output[0]) as choice:
        return choice.read().strip() + ".txt"
rule aggregate:
    input: selected
    output: "aggregate.txt"
    shell: "cp {input} {output}"
checkpoint pick:
    output: "choice"
    shell: "echo new > {output}"
"#,
        )
        .unwrap();
        for (path, bytes) in [
            ("choice", "STALE"),
            ("aggregate.txt", "old"),
            ("new.txt", "new bytes"),
        ] {
            std::fs::write(folder.path().join(path), bytes).unwrap();
        }
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            forcerun: vec!["pick".into()],
            until: if until {
                vec!["choice".into()]
            } else {
                Vec::new()
            },
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let tasks = driver.start().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].step, "pick");
        assert_eq!(tasks[0].reuse, Reuse::Denied);
        let made = folder.path().join("made-choice");
        std::fs::write(&made, "new").unwrap();
        let next = driver
            .complete(Outcome {
                id: tasks[0].id,
                files: vec![OutputFile {
                    path: "choice".into(),
                    location: made.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                }],
                ..Outcome::default()
            })
            .unwrap();
        if until {
            assert!(next.is_empty());
            driver.finish().unwrap();
        } else {
            assert_eq!(next.len(), 1);
            assert_eq!(next[0].step, "aggregate");
            assert_eq!(next[0].reuse, Reuse::Denied);
            assert!(next[0].inputs.iter().any(|input| input.path == "new.txt"));
        }
    }
}

#[test]
fn bypasses_group_reuse() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule consume:
    input: "socket"
    output: "out"
    shell: "cat {input} > {output}"
rule server:
    output: service("socket")
    shell: "touch {output}; sleep 1000"
"#,
    )
    .unwrap();
    std::fs::write(folder.path().join("out"), "current").unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        forcerun: vec!["consume".into()],
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let tasks = driver.start().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "server");
    assert_eq!(tasks[0].outputs, ["out"]);
    assert_eq!(tasks[0].reuse, Reuse::Denied);
}

/// The error of planning `target` with a Snakefile where every file of `present` is there.
fn plan_error(snakefile: &str, target: &str, present: &[&str]) -> Option<String> {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
    for name in present {
        std::fs::write(folder.path().join(name), name).unwrap();
    }
    let launch = Launch {
        target: folder.path().into(),
        targets: vec![target.into()],
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let started = snakemake_runtime::driver(&launch).unwrap().start();
    started.err().map(|error| error.message)
}

/// Snakemake 9.27 takes an input that is there when its rule cannot run, but not a target: its
/// `DAG.init` fails then, also for a file that no rule makes.
#[test]
fn needs_target_producers() {
    let snakefile = "rule use:\n    input: 'made.txt'\n    output: 'used.txt'\n    shell: 'unused'\nrule make:\n    input: 'gone.txt'\n    output: 'made.txt'\n    shell: 'unused'\n";
    let present = ["made.txt", "raw.txt"];
    assert_eq!(plan_error(snakefile, "used.txt", &present), None);
    for (target, expected) in [
        ("made.txt", "Missing input files for rule make"),
        ("raw.txt", "No rule to produce raw.txt"),
    ] {
        let error = plan_error(snakefile, target, &present).expect("an error");
        assert!(error.contains(expected), "{target}: {error}");
    }
}

/// Two rules that make the same file stop Snakemake 9.27 also when the file is there, as target
/// and as input: it hides no `AmbiguousRuleException` in `DAG.update_`.
#[test]
fn reports_ambiguous_files() {
    let snakefile = "rule use:\n    input: 'made.txt'\n    output: 'used.txt'\n    shell: 'unused'\nrule one:\n    output: 'made.txt'\n    shell: 'unused'\nrule two:\n    output: 'made.txt'\n    shell: 'unused'\n";
    for target in ["used.txt", "made.txt"] {
        for present in [&["made.txt"][..], &[]] {
            let error = plan_error(snakefile, target, present).expect("an error");
            assert!(error.contains("ambiguous"), "{target}: {error}");
        }
    }
    let ordered = format!("ruleorder: one > two\n{snakefile}");
    assert_eq!(plan_error(&ordered, "used.txt", &["made.txt"]), None);
}

/// Snakemake 9.27 makes a missing log or benchmark that was asked for by its path, although the
/// outputs of the rule are there, and a missing benchmark of a rule that was asked for by name.
#[test]
fn makes_missing_logs() {
    let snakefile = "rule make:\n    output: 'made.txt'\n    log: 'make.log'\n    benchmark: 'make.tsv'\n    shell: 'unused'\n";
    let all = ["made.txt", "make.log", "make.tsv"];
    for (target, missing, runs) in [
        ("make.log", "make.log", true),
        ("make.tsv", "make.tsv", true),
        ("make", "make.tsv", true),
        ("make", "make.log", false),
        ("made.txt", "make.log", false),
        ("made.txt", "make.tsv", false),
        ("make.log", "", false),
    ] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
        for name in all.into_iter().filter(|name| *name != missing) {
            std::fs::write(folder.path().join(name), name).unwrap();
        }
        let launch = Launch {
            target: folder.path().into(),
            targets: vec![target.into()],
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let tasks = snakemake_runtime::driver(&launch).unwrap().start().unwrap();
        assert_eq!(tasks.len(), usize::from(runs), "{target} without {missing}");
    }
}

/// A run that `until` ends before a target names no result for it: a file of an earlier run there
/// is none of this run.
#[test]
fn leaves_unplanned_results() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("Snakefile"), WORKFLOW).unwrap();
    std::fs::write(folder.path().join("b.x"), "old").unwrap();
    for (until, expected) in [(vec!["a.x".to_owned()], 0), (Vec::new(), 1)] {
        let launch = Launch {
            target: folder.path().into(),
            targets: vec!["b.x".into()],
            until: until.clone(),
            scratch: folder.path().join("scratch"),
            simulated: true,
            ..Launch::default()
        };
        let (settings, run) = (Default::default(), Default::default());
        let mut driver = snakemake_runtime::spawn_driver(&launch, settings, run).unwrap();
        let mut executor = Simulator::new(folder.path().join("simulator"));
        let result = Engine::new(&mut executor).run("until", &mut driver);
        assert!(result.error.is_none(), "{:?}", result.error);
        let exported = driver.exported().unwrap();
        let named = exported["targets"].as_array().map_or(0, Vec::len);
        assert_eq!(named, expected, "{until:?}: {exported}");
    }
}

/// Relative file targets like `./x` are normalized before planning and exporting results.
#[test]
fn normalizes_relative_targets() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        "rule file:\n    output: 'made.txt'\n    shell: 'touch {output}'\nrule dir:\n    output: directory('out')\n    shell: 'mkdir -p {output}'\n",
    )
    .unwrap();
    for (target, class) in [
        ("./made.txt", "File"),
        ("sub/../made.txt", "File"),
        ("./out", "Directory"),
    ] {
        let launch = Launch {
            target: folder.path().into(),
            targets: vec![target.into()],
            scratch: folder.path().join("scratch"),
            simulated: true,
            ..Launch::default()
        };
        let (settings, run) = (Default::default(), Default::default());
        let mut driver = snakemake_runtime::spawn_driver(&launch, settings, run).unwrap();
        let mut executor = Simulator::new(folder.path().join("simulator"));
        let result = Engine::new(&mut executor).run("targets", &mut driver);
        assert!(result.error.is_none(), "{target}: {:?}", result.error);
        let exported = driver.exported().unwrap();
        assert_eq!(
            exported["targets"][0]["class"], class,
            "{target}: {exported}"
        );
    }
}

/// A relative file target like `./report` must not turn into a rule of the same name.
#[test]
fn keeps_rule_targets() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        "rule report:\n    output: 'wrong.txt'\n    shell: 'touch {output}'\nrule make:\n    output: 'report'\n    shell: 'touch {output}'\n",
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        targets: vec!["./report".into()],
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let started = snakemake_runtime::driver(&launch).unwrap().start();
    assert!(started.is_err(), "ran wrong rule: {started:?}");
    let rule = Launch {
        targets: vec!["report".into()],
        ..launch
    };
    let tasks = snakemake_runtime::driver(&rule).unwrap().start().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].step, "report");
}
