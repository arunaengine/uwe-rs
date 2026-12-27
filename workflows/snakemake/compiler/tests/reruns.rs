//! Runs compiled Snakemake workflows whose jobs share the working directory, as on the local
//! executor, and ends each task by hand to check which jobs start after it.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use snakemake_runtime::{RunSettings, Settings};
use workflow_graph::{Driver, Launch, Outcome, OutputFile, Task};

/// A folder and the working directory in it, where `raw.txt` is two hours old.
fn working() -> (tempfile::TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let work = folder.path().join("work");
    std::fs::create_dir(&work).unwrap();
    aged(&work, "raw.txt", "raw", 2);
    (folder, work)
}

/// Writes a file of the working directory that last changed `hours` ago.
fn aged(work: &Path, name: &str, text: &str, hours: u64) {
    std::fs::write(work.join(name), text).unwrap();
    let opened = std::fs::File::options().write(true).open(work.join(name));
    let time = SystemTime::now() - Duration::from_secs(hours * 3600);
    opened.unwrap().set_modified(time).unwrap();
}

/// The driver of a run of `snakefile` in `work`, which compiles it as a whole.
fn driver(folder: &Path, work: &Path, snakefile: &str) -> Box<dyn Driver> {
    going_driver(folder, work, snakefile, false)
}

/// Such a driver of a run that may keep going after a failure.
fn going_driver(folder: &Path, work: &Path, snakefile: &str, keep_going: bool) -> Box<dyn Driver> {
    let target = work.join("Snakefile");
    std::fs::write(&target, snakefile).unwrap();
    let run = RunSettings {
        workdir: Some(work.to_owned()),
        shared_workdir: true,
        ..RunSettings::default()
    };
    let scratch = folder.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let launch = Launch {
        target,
        scratch: scratch.clone(),
        keep_going,
        ..Launch::default()
    };
    let settings = Settings::default();
    let compiled = snakemake_compiler::compile(&launch, settings, run.clone(), &scratch).unwrap();
    assert!(compiled.full(), "{:?}", compiled.kept);
    let target = scratch.join("compiled.wir.json");
    let text = serde_json::to_string(&compiled.document).unwrap();
    std::fs::write(&target, text).unwrap();
    let mut settings = wir_runtime::Settings::default();
    settings.snakemake.run = run;
    wir_runtime::snakemake::register(&mut settings.adapters, settings.snakemake.clone());
    wir_runtime::driver(&Launch { target, ..launch }, settings).unwrap()
}

/// Writes `text` into the outputs of the running task of `step` and ends the task well; the
/// next tasks join `tasks`.
fn end(driver: &mut dyn Driver, tasks: &mut Vec<Task>, step: &str, text: &str) {
    let position = tasks.iter().position(|task| task.step == step);
    let task = tasks.remove(position.expect("a running task"));
    let files = (task.outputs.iter()).map(|output| {
        std::fs::write(output, text).unwrap();
        OutputFile {
            path: output.clone(),
            location: output.clone(),
            ..OutputFile::default()
        }
    });
    let outcome = Outcome {
        id: task.id,
        attempt: 1,
        files: files.collect(),
        ..Outcome::default()
    };
    tasks.extend(driver.complete(outcome).unwrap());
    while driver.wake_at().is_some() {
        tasks.extend(driver.wake().unwrap());
    }
}

/// The steps of the running tasks in the order of their names.
fn steps(tasks: &[Task]) -> Vec<&str> {
    let mut steps: Vec<_> = tasks.iter().map(|task| task.step.as_str()).collect();
    steps.sort_unstable();
    steps
}

/// Three jobs that each take the only `slots` of the run, and one that takes none.
fn limited(work: &Path) -> &'static str {
    let profile = work.join("profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "resources: [slots=1]\n").unwrap();
    "rule all:\n    input: expand('o{i}', i=range(3)), 'free'\nrule make:\n    output: 'o{i}'\n    resources: slots=1\n    shell: 'unused'\nrule free:\n    output: 'free'\n    shell: 'unused'\n"
}

/// The jobs of a compiled run share the global resources of its profile, as in a native run.
#[test]
fn shares_global_resources() {
    let (folder, work) = working();
    let mut driver = driver(folder.path(), &work, limited(&work));
    let mut tasks = driver.start().unwrap();
    assert_eq!(steps(&tasks), ["free", "make"]);
    end(driver.as_mut(), &mut tasks, "free", "made");
    assert_eq!(steps(&tasks), ["make"], "the slot is still taken");
    for _ in 0..2 {
        end(driver.as_mut(), &mut tasks, "make", "made");
        assert_eq!(steps(&tasks), ["make"]);
    }
    end(driver.as_mut(), &mut tasks, "make", "made");
    end(driver.as_mut(), &mut tasks, "all", "");
    driver.finish().unwrap();
}

/// Snakemake's scheduler holds a group job back as well; the jobs of one layer add up.
#[test]
fn shares_group_resources() {
    let (folder, work) = working();
    limited(&work);
    let snakefile = "rule all:\n    input: expand('b{i}', i=range(2))\nrule a:\n    output: 'a{i}'\n    group: lambda wildcards: 'g' + wildcards.i\n    resources: slots=1\n    shell: 'unused'\nrule b:\n    input: 'a{i}'\n    output: 'b{i}'\n    group: lambda wildcards: 'g' + wildcards.i\n    shell: 'unused'\n";
    let mut driver = driver(folder.path(), &work, snakefile);
    let mut tasks = driver.start().unwrap();
    assert_eq!(tasks.len(), 1, "one group at a time: {:?}", steps(&tasks));
    let step = tasks[0].step.clone();
    end(driver.as_mut(), &mut tasks, &step, "made");
    assert_eq!(tasks.len(), 1, "the other group: {:?}", steps(&tasks));
    assert_ne!(tasks[0].step, "all");
}

/// After a failed job a waiting one starts only in a run that keeps going, and else its old
/// output stays and it counts as no failure.
#[test]
fn holds_failed_runs() {
    for keep_going in [false, true] {
        let (folder, work) = working();
        let snakefile = limited(&work);
        let mut driver = going_driver(folder.path(), &work, snakefile, keep_going);
        let mut tasks = driver.start().unwrap();
        end(driver.as_mut(), &mut tasks, "free", "made");
        for (index, step) in ["o0", "o1", "o2"].iter().enumerate() {
            aged(&work, step, "old", index as u64 + 1);
        }
        let outcome = Outcome {
            id: tasks[0].id,
            attempt: 1,
            exit_code: 1,
            ..Outcome::default()
        };
        let next = driver.complete(outcome).unwrap();
        assert_eq!(next.len(), usize::from(keep_going), "{:?}", steps(&next));
        if !keep_going {
            let error = driver.finish().unwrap_err().message;
            assert!(!error.contains("more ops failed"), "{error}");
            let kept = ["o0", "o1", "o2"]
                .iter()
                .filter(|file| work.join(file).exists());
            assert_eq!(kept.count(), 2, "the outputs of the waiting jobs");
        }
    }
}

/// A checkpoint that runs while another one ends is not up to date: the jobs after it read
/// its whole output, not the part that was there when the run planned again.
#[test]
fn reads_whole_checkpoints() {
    let snakefile = r#"
rule all:
    input: "other.txt", "agg.txt"
def chosen(wildcards):
    return open(checkpoints.pick.get().output[0]).read().split()
checkpoint pick:
    output: "choice.txt"
    shell: "unused"
rule agg:
    input: chosen
    output: "agg.txt"
    shell: "unused"
def listed(wildcards):
    return open(checkpoints.second.get().output[0]).read().split()
checkpoint second:
    input: "raw.txt"
    output: "list.txt"
    shell: "unused"
rule other:
    input: listed
    output: "other.txt"
    shell: "unused"
"#;
    let (folder, work) = working();
    aged(&work, "more.txt", "more", 2);
    let mut driver = driver(folder.path(), &work, snakefile);
    let mut tasks = driver.start().unwrap();
    assert_eq!(steps(&tasks), ["pick", "second"]);
    std::fs::write(work.join("list.txt"), "raw.txt\n").unwrap();
    end(driver.as_mut(), &mut tasks, "pick", "raw.txt");
    assert_eq!(steps(&tasks), ["agg", "second"]);
    end(driver.as_mut(), &mut tasks, "second", "raw.txt\nmore.txt");
    assert_eq!(steps(&tasks), ["agg", "other"]);
    let other = tasks.iter().find(|task| task.step == "other").unwrap();
    let read = |name: &str| (other.inputs.iter()).any(|input| input.path.ends_with(name));
    assert!(read("raw.txt") && read("more.txt"), "{:?}", other.inputs);
}

/// A result `x.vcf` whose temporary input `x.bam` goes once the run made it.
const TEMPORARY: &str = r#"
rule all:
    input: "x.vcf"
rule map:
    input: "raw.txt"
    output: temp("x.bam")
    shell: "unused"
rule call:
    input: "x.bam"
    output: "x.vcf"
    resources: size=lambda wildcards, input: input.size
    shell: "first {resources.size}"
"#;

/// Snakemake 9.27 makes the temporary input of a changed rule again (`update_needrun`), and
/// finds nothing to do while no rule changed, whatever the size of the removed file was.
#[test]
fn remakes_temporary_inputs() {
    let (folder, work) = working();
    let changed = TEMPORARY.replace("first", "second");
    let runs = [
        (TEMPORARY, &["map", "call", "all"][..]),
        (TEMPORARY, &[]),
        (&changed, &["map", "call", "all"]),
    ];
    for (snakefile, expected) in runs {
        let mut driver = driver(folder.path(), &work, snakefile);
        let mut tasks = driver.start().unwrap();
        for step in expected {
            assert_eq!(steps(&tasks), [*step]);
            end(driver.as_mut(), &mut tasks, step, "made");
        }
        assert!(tasks.is_empty(), "{:?}", steps(&tasks));
        driver.finish().unwrap();
        assert!(!work.join("x.bam").exists());
    }
}

/// New raw data makes a result again also when the temporary file between them is gone.
#[test]
fn follows_new_sources() {
    let (folder, work) = working();
    aged(&work, "x.vcf", "old", 3);
    let mut driver = driver(folder.path(), &work, TEMPORARY);
    let mut tasks = driver.start().unwrap();
    for step in ["map", "call", "all"] {
        assert_eq!(steps(&tasks), [step]);
        end(driver.as_mut(), &mut tasks, step, "made");
    }
    driver.finish().unwrap();
    assert_eq!(std::fs::read_to_string(work.join("x.vcf")).unwrap(), "made");
}

/// A compiled workflow with a checkpoint names the results of the targets asked for at the end
/// of the run, including targets discovered after the checkpoint ran.
#[test]
fn names_checkpoint_results() {
    let snakefile = r#"
def chosen(wildcards):
    return open(checkpoints.pick.get().output[0]).read().strip()
rule all:
    input: final=chosen
checkpoint pick:
    output: "choice.txt"
    shell: "unused"
rule make:
    output: "made/{name}.txt"
    shell: "unused"
"#;
    let (folder, work) = working();
    let target = work.join("Snakefile");
    std::fs::write(&target, snakefile).unwrap();
    let run = RunSettings {
        workdir: Some(work.clone()),
        shared_workdir: true,
        ..RunSettings::default()
    };
    let scratch = folder.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let launch = Launch {
        target,
        scratch: scratch.clone(),
        output_dir: Some(work.clone()),
        ..Launch::default()
    };
    let compiled =
        snakemake_compiler::compile(&launch, Settings::default(), run.clone(), &scratch).unwrap();
    assert!(compiled.full(), "{:?}", compiled.kept);
    let target = scratch.join("compiled.wir.json");
    std::fs::write(&target, serde_json::to_string(&compiled.document).unwrap()).unwrap();
    let mut settings = wir_runtime::Settings::default();
    settings.snakemake.run = run;
    wir_runtime::snakemake::register(&mut settings.adapters, settings.snakemake.clone());
    let mut driver = wir_runtime::driver(&Launch { target, ..launch }, settings).unwrap();
    let mut tasks = driver.start().unwrap();
    assert_eq!(steps(&tasks), ["pick"]);
    end(driver.as_mut(), &mut tasks, "pick", "made/a.txt\n");
    assert_eq!(steps(&tasks), ["make"]);
    end(driver.as_mut(), &mut tasks, "make", "ok\n");
    assert_eq!(steps(&tasks), ["all"]);
    end(driver.as_mut(), &mut tasks, "all", "");
    assert!(tasks.is_empty(), "{:?}", steps(&tasks));
    driver.finish().unwrap();
    let results = driver.results().expect("run results");
    assert_eq!(results["final"]["class"], "File", "{results}");
    assert_eq!(results["final"]["basename"], "a.txt", "{results}");
    assert_eq!(
        results["final"]["location"],
        work.join("made/a.txt").to_string_lossy().as_ref(),
        "{results}"
    );
}

/// In a compiled non-shared run, a temporary output that a checkpoint later selects as target
/// is delivered when the run finishes.
#[test]
fn delivers_compiled_temp() {
    struct Local(PathBuf);
    impl workflow_graph::Executor for Local {
        fn run(&mut self, attempt: workflow_graph::Attempt) -> workflow_graph::Running {
            let task = &attempt.task;
            let text = match task.step.as_str() {
                "pick" => "tmp\n",
                "prep" => "fresh",
                _ => "mid",
            };
            let files = (task.outputs.iter())
                .map(|output| {
                    let made = self.0.join(format!("{}-{output}", task.id));
                    std::fs::write(&made, text).unwrap();
                    OutputFile {
                        path: output.clone(),
                        location: made.to_string_lossy().into_owned(),
                        ..OutputFile::default()
                    }
                })
                .collect();
            workflow_graph::Running::ended(Ok(Outcome {
                id: task.id,
                files,
                ..Outcome::default()
            }))
        }

        fn files(&self) -> Option<std::sync::Arc<dyn workflow_graph::Files>> {
            Some(std::sync::Arc::new(workflow_graph::LocalFiles))
        }
    }

    let snakefile = "def chosen(wildcards):\n    return open(checkpoints.pick.get().output[0]).read().strip()\nrule all:\n    input: 'mid.txt', chosen\nrule prep:\n    input: 'raw.txt'\n    output: temp('tmp')\n    shell: 'unused'\nrule mid:\n    input: 'tmp'\n    output: 'mid.txt'\n    shell: 'unused'\ncheckpoint pick:\n    input: 'mid.txt'\n    output: 'choice.txt'\n    shell: 'unused'\n";
    let (folder, work) = working();
    let target = work.join("Snakefile");
    std::fs::write(&target, snakefile).unwrap();
    let run = RunSettings {
        workdir: Some(work.clone()),
        ..RunSettings::default()
    };
    let scratch = folder.path().join("scratch");
    let made = folder.path().join("made");
    let out = folder.path().join("out");
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::create_dir_all(&made).unwrap();
    let launch = Launch {
        target,
        scratch: scratch.clone(),
        output_dir: Some(out.clone()),
        ..Launch::default()
    };
    let compiled =
        snakemake_compiler::compile(&launch, Settings::default(), run.clone(), &scratch).unwrap();
    assert!(compiled.full(), "{:?}", compiled.kept);
    let target = scratch.join("compiled.wir.json");
    std::fs::write(&target, serde_json::to_string(&compiled.document).unwrap()).unwrap();
    let mut settings = wir_runtime::Settings::default();
    settings.snakemake.run = run;
    wir_runtime::snakemake::register(&mut settings.adapters, settings.snakemake.clone());
    let mut driver = wir_runtime::driver(&Launch { target, ..launch }, settings).unwrap();
    let mut executor = Local(made);
    let execution = workflow_graph::Engine::new(&mut executor).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    assert_eq!(std::fs::read_to_string(work.join("tmp")).unwrap(), "fresh");
    assert_eq!(std::fs::read_to_string(out.join("tmp")).unwrap(), "fresh");
}

/// Relative file targets like `./x` and `sub/../x` work in compiled runs as well.
#[test]
fn compiles_relative_targets() {
    let snakefile = "rule file:\n    output: 'made.txt'\n    shell: 'touch {output}'\n";
    for asked in ["./made.txt", "sub/../made.txt"] {
        let (folder, work) = working();
        let target = work.join("Snakefile");
        std::fs::write(&target, snakefile).unwrap();
        let run = RunSettings {
            workdir: Some(work.clone()),
            shared_workdir: true,
            ..RunSettings::default()
        };
        let scratch = folder.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let launch = Launch {
            target,
            targets: vec![asked.into()],
            scratch: scratch.clone(),
            output_dir: Some(work.clone()),
            ..Launch::default()
        };
        let compiled =
            snakemake_compiler::compile(&launch, Settings::default(), run.clone(), &scratch)
                .unwrap();
        assert!(compiled.full(), "{asked}: {:?}", compiled.kept);
        let target = scratch.join("compiled.wir.json");
        std::fs::write(&target, serde_json::to_string(&compiled.document).unwrap()).unwrap();
        let mut settings = wir_runtime::Settings::default();
        settings.snakemake.run = run;
        wir_runtime::snakemake::register(&mut settings.adapters, settings.snakemake.clone());
        let mut driver = wir_runtime::driver(&Launch { target, ..launch }, settings).unwrap();
        let mut tasks = driver.start().unwrap();
        assert_eq!(steps(&tasks), ["file"], "{asked}");
        end(driver.as_mut(), &mut tasks, "file", "ok\n");
        assert!(tasks.is_empty(), "{asked}");
        driver.finish().unwrap();
        let results = driver.results().expect("run results");
        assert_eq!(
            results["targets"][0]["basename"], "made.txt",
            "{asked}: {results}"
        );
    }
}

/// A compiled run in a shared folder acknowledges every delivery queued at finish, even when
/// none carries a signature record.
#[test]
fn finishes_compiled_deliveries() {
    struct Local;
    impl workflow_graph::Executor for Local {
        fn run(&mut self, attempt: workflow_graph::Attempt) -> workflow_graph::Running {
            let task = &attempt.task;
            let folder = PathBuf::from(task.workdir.as_deref().unwrap_or_default());
            let out = folder.join("out.txt");
            std::fs::write(&out, "done\n").unwrap();
            let started = SystemTime::UNIX_EPOCH;
            let ended = started + Duration::from_secs(1);
            workflow_graph::Running::ended(Ok(Outcome {
                id: task.id,
                files: vec![OutputFile {
                    path: out.to_string_lossy().into_owned(),
                    location: out.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                }],
                started: Some(started),
                ended: Some(ended),
                ..Outcome::default()
            }))
        }

        fn files(&self) -> Option<std::sync::Arc<dyn workflow_graph::Files>> {
            Some(std::sync::Arc::new(workflow_graph::LocalFiles))
        }
    }

    let snakefile = "rule make:\n    output: 'out.txt'\n    log: 'a.log', 'b.log'\n    benchmark: 'job.tsv'\n    shell: 'unused'\n";
    let (folder, work) = working();
    let mut driver = driver(folder.path(), &work, snakefile);
    let mut executor = Local;
    let execution = workflow_graph::Engine::new(&mut executor).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    assert!(work.join("a.log").is_file());
    assert!(work.join("b.log").is_file());
    assert!(work.join("job.tsv").is_file());
}
