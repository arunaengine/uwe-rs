//! Checks jobs that run in the one working directory that they share, as in Snakemake.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use workflow_graph::{Attempt, Engine, Executor, Launch, Outcome, OutputFile, Running, Writable};

/// What a job does in the folder where it starts; its exit code.
type Step = fn(&Path) -> i32;

/// Runs each task as its rule's step in the folder where the task starts, and collects the
/// outputs that are there, as the local executor does.
struct Host {
    steps: HashMap<&'static str, Step>,
    store: PathBuf,
    tasks: Vec<workflow_graph::Task>,
    /// Answers every task from a stored result that holds `cached`, as a cache hit does.
    cached: bool,
}

impl Executor for Host {
    fn run(&mut self, attempt: Attempt) -> Running {
        let task = (*attempt.task).clone();
        self.tasks.push(task.clone());
        let mut folder = PathBuf::from(task.workdir.clone().unwrap_or_default());
        // A job of a shadow directory changes into it first.
        if task.command.first().is_some_and(|word| word == "sh")
            && task
                .command
                .get(2)
                .is_some_and(|word| word.contains("cd \"$1\""))
        {
            folder = PathBuf::from(&task.command[4]);
        }
        if self.cached {
            let mut files = Vec::new();
            for (number, output) in task.outputs.iter().enumerate() {
                let location = self.store.join(format!("cached-{}-{number}", task.id));
                std::fs::write(&location, "cached").expect("a stored output");
                // The store keeps its files read-only.
                let mut permissions = std::fs::metadata(&location).unwrap().permissions();
                permissions.set_readonly(true);
                std::fs::set_permissions(&location, permissions).unwrap();
                files.push(OutputFile {
                    path: output.clone(),
                    location: location.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                });
            }
            return Running::ended(Ok(Outcome {
                id: task.id,
                files,
                cached: true,
                ..Outcome::default()
            }));
        }
        let exit_code = match self.steps.get(task.step.as_str()) {
            Some(step) => step(&folder),
            None => 0,
        };
        let mut files = Vec::new();
        for output in &task.outputs {
            let path = Path::new(output.trim_end_matches('/'));
            let Ok(metadata) = std::fs::metadata(path) else {
                continue;
            };
            let location = self.store.join(format!("{}-{}", task.id, files.len()));
            if metadata.is_file() {
                std::fs::copy(path, &location).expect("copies an output");
            }
            files.push(OutputFile {
                path: output.clone(),
                location: location.to_string_lossy().into_owned(),
                directory: metadata.is_dir(),
                ..OutputFile::default()
            });
        }
        Running::ended(Ok(Outcome {
            id: task.id,
            exit_code,
            files,
            ..Outcome::default()
        }))
    }
}

/// A folder with an empty working directory `work`.
fn folder() -> tempfile::TempDir {
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::create_dir_all(folder.path().join("work")).expect("a working directory");
    folder
}

#[test]
fn shares_undeclared_files() {
    let snakefile = r#"
rule all:
    input: "b.txt"
rule a:
    output: "a.txt", "link.txt"
    shell: "unused"
rule b:
    input: "a.txt"
    output: "b.txt"
    shell: "unused"
"#;
    let steps: [(&str, Step); 2] = [
        ("a", |folder| {
            std::fs::write(folder.join("a.txt"), "a\n").unwrap();
            std::fs::write(folder.join("undeclared.txt"), "hidden\n").unwrap();
            std::os::unix::fs::symlink("a.txt", folder.join("link.txt")).unwrap();
            0
        }),
        ("b", |folder| {
            let a = std::fs::read_to_string(folder.join("a.txt")).unwrap();
            let hidden = std::fs::read_to_string(folder.join("undeclared.txt")).unwrap();
            std::fs::write(folder.join("b.txt"), a + &hidden).unwrap();
            0
        }),
    ];
    let (folder, host, error) = run(folder(), snakefile, &steps);
    assert_eq!(error, None);
    let work = folder.path().join("work");
    assert_eq!(
        std::fs::read_to_string(work.join("b.txt")).unwrap(),
        "a\nhidden\n"
    );
    assert!(
        std::fs::symlink_metadata(work.join("link.txt"))
            .unwrap()
            .is_symlink()
    );
    let task = host.tasks.iter().find(|task| task.step == "b").unwrap();
    let place = task
        .inputs
        .iter()
        .find(|input| input.writable == Writable::Shared);
    assert_eq!(
        place.map(|input| Path::new(&input.source)),
        Some(work.as_path())
    );
    assert_eq!(task.workdir.as_deref().map(Path::new), Some(work.as_path()));
    // The job sees the time zone of this machine, as Snakemake's commands do.
    let zone = task
        .inputs
        .iter()
        .any(|input| input.path == "/etc/localtime");
    assert_eq!(zone, Path::new("/etc/localtime").exists());
    assert_eq!(task.outputs, [work.join("b.txt").to_string_lossy()]);
}

/// Snakemake 9.27 fails test_symlink_temp: the temporary file is gone once the job after it
/// ended, so the link to it that the next job reads points nowhere.
#[test]
fn removes_temporary_targets() {
    let snakefile = r#"
rule all:
    input: "3.a"
rule one:
    output: temp("1.a")
    shell: "unused"
rule two:
    input: "1.a"
    output: temp("2.a")
    shell: "unused"
rule three:
    input: "2.a"
    output: "3.a"
    shell: "unused"
"#;
    let steps: [(&str, Step); 3] = [
        ("one", |folder| {
            std::fs::write(folder.join("1.a"), "").unwrap();
            0
        }),
        ("two", |folder| {
            std::os::unix::fs::symlink("1.a", folder.join("2.a")).unwrap();
            0
        }),
        ("three", |folder| {
            std::fs::write(folder.join("3.a"), "").unwrap();
            0
        }),
    ];
    let (folder, host, error) = run(folder(), snakefile, &steps);
    assert!(
        !folder.path().join("work/1.a").exists(),
        "the temporary file is gone"
    );
    let error = error.expect("the run fails");
    assert!(
        error.contains("Missing files") && error.contains("2.a"),
        "{error}"
    );
    assert!(host.tasks.iter().all(|task| task.step != "three"));
}

#[test]
fn moves_shadow_outputs() {
    let snakefile = r#"
rule all:
    input: "out/result.txt"
rule shadowed:
    input: "in.txt"
    output: "out/result.txt"
    log: "logs/shadowed.log"
    shadow: "copy-minimal"
    shell: "unused"
"#;
    let steps: [(&str, Step); 1] = [("shadowed", |folder| {
        let input = folder.join("in.txt");
        let copied = !std::fs::symlink_metadata(&input).unwrap().is_symlink();
        std::fs::write(folder.join("junk.txt"), "").unwrap();
        std::fs::write(folder.join("out/result.txt"), format!("{copied}")).unwrap();
        std::fs::write(folder.join("logs/shadowed.log"), "log").unwrap();
        0
    })];
    let folder = folder();
    std::fs::write(folder.path().join("work/in.txt"), "x").unwrap();
    let (other, _host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let work = other.path().join("work");
    assert_eq!(
        std::fs::read_to_string(work.join("out/result.txt")).unwrap(),
        "true"
    );
    assert!(work.join("logs/shadowed.log").is_file());
    assert!(!work.join("junk.txt").exists());
    let shadows = std::fs::read_dir(work.join(".snakemake/shadow"))
        .unwrap()
        .count();
    assert_eq!(shadows, 0, "the shadow directory is gone");
}

/// The declared inputs of a `copy-minimal` shadow count for the cache key like any other: the
/// task names each one where it lies, so that a changed input is not a stale stored result.
#[test]
fn keys_copied_inputs() {
    let snakefile = r#"
rule all:
    input: "b.txt"
rule copy:
    input: "a.txt"
    output: "b.txt"
    shadow: "copy-minimal"
    shell: "cat {input} > {output}"
"#;
    let steps: [(&str, Step); 1] = [("copy", |folder| {
        std::fs::copy(folder.join("a.txt"), folder.join("b.txt")).unwrap();
        0
    })];
    let folder = folder();
    std::fs::write(folder.path().join("work/a.txt"), "x").unwrap();
    let (folder, host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let work = folder.path().join("work");
    let task = host.tasks.iter().find(|task| task.step == "copy").unwrap();
    let input = task
        .inputs
        .iter()
        .find(|input| Path::new(&input.source) == work.join("a.txt"));
    assert_eq!(
        input.map(|input| input.writable),
        Some(Writable::No),
        "{:?}",
        task.inputs
    );
}

/// The current content of an `update()` output counts for the cache key of a shared job, so
/// that a stored result of a run that began with other content never replaces the file.
#[test]
fn keys_updated_outputs() {
    let snakefile = r#"
rule add:
    input: "in.txt"
    output: update("acc.txt")
    shell: "echo more >> {output}"
"#;
    let steps: [(&str, Step); 1] = [("add", |folder| {
        let old = std::fs::read_to_string(folder.join("acc.txt")).unwrap();
        std::fs::write(folder.join("acc.txt"), old + "more\n").unwrap();
        0
    })];
    let folder = folder();
    let acc = folder.path().join("work/acc.txt");
    std::fs::write(&acc, "first\n").unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let file = std::fs::File::open(&acc).unwrap();
    file.set_modified(hour_ago).unwrap();
    std::fs::write(folder.path().join("work/in.txt"), "new").unwrap();
    let (folder, host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let work = folder.path().join("work");
    let task = host.tasks.iter().find(|task| task.step == "add").unwrap();
    let keyed = (task.inputs.iter()).any(|input| Path::new(&input.source) == work.join("acc.txt"));
    assert!(keyed, "{:?}", task.inputs);
    let text = std::fs::read_to_string(work.join("acc.txt")).unwrap();
    assert_eq!(text, "first\nmore\n");
    assert!(!work.join(".snakemake/backups/acc.txt").exists());
}

/// As Snakemake 9.27 does, an output without `directory()` that is a folder with files stays
/// before and after its job: the job then fails, and the files are still there.
#[test]
fn keeps_full_folders() {
    let snakefile = "rule a:\n    input: 'in.txt'\n    output: 'out'\n    shell: 'unused'\n";
    let folder = folder();
    let out = folder.path().join("work/out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("keep.txt"), "x").unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let opened = std::fs::File::open(&out).unwrap();
    opened.set_modified(hour_ago).unwrap();
    std::fs::write(folder.path().join("work/in.txt"), "new").unwrap();
    let (folder, _host, error) = run(folder, snakefile, &[]);
    let error = error.expect("the run fails");
    assert!(error.contains("ImproperOutputException"), "{error}");
    let kept = folder.path().join("work/out/keep.txt");
    assert_eq!(std::fs::read_to_string(kept).unwrap(), "x");
}

/// As Snakemake 9.27 does, an output that is there and read-only stops the run before any
/// job, also without `protected()`, and the file stays as it was.
#[test]
fn refuses_readonly_outputs() {
    let snakefile = "rule a:\n    input: 'in.txt'\n    output: 'out.txt'\n    shell: 'unused'\n";
    let folder = folder();
    let out = folder.path().join("work/out.txt");
    std::fs::write(&out, "old").unwrap();
    let mut permissions = std::fs::metadata(&out).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&out, permissions).unwrap();
    // Root may write any file, so Snakemake protects nothing from it.
    if std::fs::OpenOptions::new().append(true).open(&out).is_ok() {
        return;
    }
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let opened = std::fs::File::open(&out).unwrap();
    opened.set_modified(hour_ago).unwrap();
    std::fs::write(folder.path().join("work/in.txt"), "new").unwrap();
    let (folder, host, error) = run(folder, snakefile, &[]);
    let error = error.expect("the run fails");
    assert!(error.contains("ProtectedOutputException"), "{error}");
    assert!(host.tasks.is_empty());
    let out = folder.path().join("work/out.txt");
    assert_eq!(std::fs::read_to_string(out).unwrap(), "old");
}

/// As Snakemake 9.27 does, a failed job gives its `update()` output the content from before
/// the job, from the backup in `.snakemake/backups`, which then goes.
#[test]
fn restores_failed_updates() {
    let snakefile =
        "rule add:\n    input: 'in.txt'\n    output: update('acc.txt')\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("add", |folder| {
        std::fs::write(folder.join("acc.txt"), "half").unwrap();
        1
    })];
    let folder = folder();
    let acc = folder.path().join("work/acc.txt");
    std::fs::write(&acc, "first\n").unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let opened = std::fs::File::open(&acc).unwrap();
    opened.set_modified(hour_ago).unwrap();
    std::fs::write(folder.path().join("work/in.txt"), "new").unwrap();
    let (folder, _host, error) = run(folder, snakefile, &steps);
    assert!(error.is_some());
    let work = folder.path().join("work");
    let text = std::fs::read_to_string(work.join("acc.txt")).unwrap();
    assert_eq!(text, "first\n");
    assert!(!work.join(".snakemake/backups/acc.txt").exists());
}

#[test]
fn removes_failed_outputs() {
    let snakefile =
        "rule broken:\n    output: 'half.txt'\n    log: 'broken.log'\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("broken", |folder| {
        std::fs::write(folder.join("half.txt"), "half").unwrap();
        std::fs::write(folder.join("broken.log"), "why").unwrap();
        1
    })];
    let (folder, _host, error) = run(folder(), snakefile, &steps);
    assert!(error.is_some());
    let work = folder.path().join("work");
    assert!(
        !work.join("half.txt").exists(),
        "Snakemake removes the outputs"
    );
    assert!(work.join("broken.log").exists(), "and keeps the log");
}

#[test]
fn touches_shared_outputs() {
    let snakefile = r#"
rule all:
    input: "flag", "kept.txt"
rule mark:
    output: touch("flag")
    shell: "unused"
rule keep:
    output: protected("kept.txt")
    shell: "unused"
"#;
    let steps: [(&str, Step); 1] = [("keep", |folder| {
        std::fs::write(folder.join("kept.txt"), "kept").unwrap();
        0
    })];
    let (folder, _host, error) = run(folder(), snakefile, &steps);
    assert_eq!(error, None);
    let work = folder.path().join("work");
    assert!(work.join("flag").is_file());
    let kept = std::fs::metadata(work.join("kept.txt")).unwrap();
    assert!(kept.permissions().readonly(), "protected");
    let records = std::fs::read_dir(work.join(".snakemake/uwe-signatures")).unwrap();
    assert_eq!(records.count(), 2, "both outputs are recorded");
}

/// As in Snakemake's test_directory, a directory output gets `.snakemake_timestamp`, and an
/// output that is a directory without `directory()` fails its job.
#[test]
fn checks_output_kinds() {
    let snakefile = r#"
rule all:
    input: "made", "plain"
rule made:
    output: directory("made")
    shell: "unused"
rule plain:
    output: "plain"
    shell: "unused"
"#;
    let steps: [(&str, Step); 2] = [
        ("made", |folder| {
            std::fs::create_dir(folder.join("made")).unwrap();
            0
        }),
        ("plain", |folder| {
            std::fs::create_dir(folder.join("plain")).unwrap();
            0
        }),
    ];
    let (folder, _host, error) = run(folder(), snakefile, &steps);
    let error = error.expect("the run fails");
    assert!(error.contains("ImproperOutputException"), "{error}");
    assert!(
        folder
            .path()
            .join("work/made/.snakemake_timestamp")
            .is_file()
    );
}

/// As in Snakemake's test_github_issue2732, a temporary input of a checkpoint goes once the
/// run planned again after the checkpoint.
#[test]
fn releases_checkpoint_inputs() {
    let snakefile = r#"
rule b1:
    output: temp("A.b1.out")
    shell: "unused"
checkpoint b2:
    input: "A.b1.out"
    output: "A.b2.out"
    shell: "unused"
def names(wildcards):
    return open(checkpoints.b2.get().output[0]).read().strip()
rule a1:
    output: "{name}.a1.out"
    shell: "unused"
rule all:
    input: lambda w: expand(rules.a1.output, name=names(w))
    default_target: True
"#;
    let steps: [(&str, Step); 3] = [
        ("b1", |folder| {
            std::fs::write(folder.join("A.b1.out"), "").unwrap();
            0
        }),
        ("b2", |folder| {
            std::fs::write(folder.join("A.b2.out"), "A\n").unwrap();
            0
        }),
        ("a1", |folder| {
            std::fs::write(folder.join("A.a1.out"), "").unwrap();
            0
        }),
    ];
    let (folder, _host, error) = run(folder(), snakefile, &steps);
    assert_eq!(error, None);
    let work = folder.path().join("work");
    assert!(work.join("A.a1.out").is_file());
    assert!(
        !work.join("A.b1.out").exists(),
        "the temporary input is gone"
    );
}

/// As in Snakemake's test_modules_all, the empty folder of a removed temporary file goes once
/// the run succeeded.
#[test]
fn removes_empty_folders() {
    let snakefile = r#"
rule all:
    input: "results/b.txt"
rule a:
    output: temp("results/a/a.txt")
    shell: "unused"
rule b:
    input: "results/a/a.txt"
    output: "results/b.txt"
    shell: "unused"
"#;
    let steps: [(&str, Step); 2] = [
        ("a", |folder| {
            std::fs::write(folder.join("results/a/a.txt"), "a").unwrap();
            0
        }),
        ("b", |folder| {
            std::fs::write(folder.join("results/b.txt"), "b").unwrap();
            0
        }),
    ];
    let (folder, _host, error) = run(folder(), snakefile, &steps);
    assert_eq!(error, None);
    let work = folder.path().join("work");
    assert!(work.join("results/b.txt").is_file());
    assert!(!work.join("results/a").exists(), "the empty folder is gone");
}

/// The outputs of a running job are marked incomplete in Snakemake's records; once the job
/// ended, well or not, no mark is left, as Snakemake's `finished` and `cleanup` remove them.
#[test]
fn marks_running_outputs() {
    let snakefile = "rule all:\n    input: 'ok.txt', 'half.txt'\nrule good:\n    output: 'ok.txt'\n    shell: 'unused'\nrule broken:\n    output: 'half.txt'\n    shell: 'unused'\n";
    let steps: [(&str, Step); 2] = [
        ("good", |folder| {
            let marks = std::fs::read_dir(folder.join(".snakemake/incomplete"));
            std::fs::write(folder.join("ok.txt"), "ok").unwrap();
            i32::from(marks.map_or(0, Iterator::count) == 0)
        }),
        ("broken", |folder| {
            std::fs::write(folder.join("half.txt"), "half").unwrap();
            1
        }),
    ];
    let (folder, _host, error) = run(folder(), snakefile, &steps);
    let error = error.expect("the run fails");
    assert!(error.contains("rule broken"), "{error}");
    let marks = folder.path().join("work/.snakemake/incomplete");
    let names: Vec<String> = std::fs::read_dir(&marks)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.is_empty(), "no mark is left: {names:?}");
}

/// As in Snakemake's test_github_issue988, a job may write into the directory output of a
/// checkpoint that ended: Snakemake checks for outputs inside others only at the start.
#[test]
fn writes_checkpoint_folders() {
    let snakefile = r#"
rule all:
    input: "all.txt"
checkpoint make:
    output: directory("files")
    shell: "unused"
def reports(wildcards):
    folder = checkpoints.make.get().output[0]
    names, = glob_wildcards(folder + "/{name}.fasta")
    return expand(folder + "/{name}.faa", name=names)
rule pattern:
    input: "{any}.fasta"
    output: "{any}.faa"
    shell: "unused"
rule gather:
    input: reports
    output: "all.txt"
    shell: "unused"
"#;
    let steps: [(&str, Step); 3] = [
        ("make", |folder| {
            std::fs::create_dir(folder.join("files")).unwrap();
            std::fs::write(folder.join("files/f0.fasta"), ">a").unwrap();
            0
        }),
        ("pattern", |folder| {
            std::fs::copy(folder.join("files/f0.fasta"), folder.join("files/f0.faa")).unwrap();
            0
        }),
        ("gather", |folder| {
            std::fs::write(folder.join("all.txt"), "").unwrap();
            0
        }),
    ];
    let (folder, _host, error) = run(folder(), snakefile, &steps);
    assert_eq!(error, None);
    assert!(folder.path().join("work/files/f0.faa").is_file());
}

/// As in Snakemake's test_service_jobs, the file of a service goes once the jobs that use it
/// ended.
#[test]
fn removes_service_files() {
    let snakefile = r#"
rule all:
    input: "test.txt"
rule a:
    output: service("foo.socket")
    shell: "unused"
rule b:
    input: "foo.socket"
    output: "test.txt"
    shell: "unused"
"#;
    let steps: [(&str, Step); 1] = [("a", |folder| {
        std::fs::write(folder.join("foo.socket"), "").unwrap();
        std::fs::write(folder.join("test.txt"), "").unwrap();
        0
    })];
    let (folder, host, error) = run(folder(), snakefile, &steps);
    assert_eq!(
        error,
        None,
        "{:?}",
        host.tasks.iter().map(|task| &task.step).collect::<Vec<_>>()
    );
    assert!(folder.path().join("work/test.txt").is_file());
    assert!(
        !folder.path().join("work/foo.socket").exists(),
        "the service file is gone"
    );
}

/// As in Snakemake's test_update_flag, a job that reads a file as it was before an update
/// runs before the job that updates the file.
#[test]
fn reads_before_updates() {
    let snakefile = r#"
rule all:
    input: "out.txt", "test.txt"
rule b:
    input: before_update("test.txt")
    output: "out.txt"
    shell: "unused"
rule a:
    input: "in.txt"
    output: update("test.txt")
    shell: "unused"
"#;
    let steps: [(&str, Step); 2] = [
        ("b", |folder| {
            std::fs::copy(folder.join("test.txt"), folder.join("out.txt")).unwrap();
            0
        }),
        ("a", |folder| {
            let old = std::fs::read_to_string(folder.join("test.txt")).unwrap();
            std::fs::write(folder.join("test.txt"), old + "bar\n").unwrap();
            0
        }),
    ];
    let folder = folder();
    let test = folder.path().join("work/test.txt");
    std::fs::write(&test, "foo\n").unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::open(&test)
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
    std::fs::write(folder.path().join("work/in.txt"), "new").unwrap();
    std::fs::write(folder.path().join("work/Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: folder.path().join("work"),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let first: Vec<String> = driver
        .start()
        .unwrap()
        .into_iter()
        .map(|task| task.step)
        .collect();
    assert_eq!(first, ["b"], "the update waits for the reader");
    drop(driver);
    let (folder, host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let order: Vec<&str> = host.tasks.iter().map(|task| task.step.as_str()).collect();
    assert_eq!(&order[..2], ["b", "a"]);
    let out = std::fs::read_to_string(folder.path().join("work/out.txt")).unwrap();
    assert_eq!(out, "foo\n");
}

/// A job that a stored result answers gets its outputs back in the working directory, with
/// the time, protection and record of a job that ran, so that Snakemake's checks agree.
#[test]
fn restores_cached_outputs() {
    let folder = folder();
    let work = folder.path().join("work");
    let snakefile = "rule all:\n    input: 'kept.txt', 'plain.txt'\nrule keep:\n    output: protected('kept.txt')\n    shell: 'unused'\nrule plain:\n    output: 'plain.txt'\n    shell: 'unused'\n";
    std::fs::write(work.join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: work.clone(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let store = folder.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let mut host = Host {
        steps: HashMap::new(),
        store,
        tasks: Vec::new(),
        cached: true,
    };
    let execution = Engine::new(&mut host).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    assert_eq!(
        std::fs::read_to_string(work.join("kept.txt")).unwrap(),
        "cached"
    );
    assert!(
        std::fs::metadata(work.join("kept.txt"))
            .unwrap()
            .permissions()
            .readonly()
    );
    let plain = std::fs::metadata(work.join("plain.txt")).unwrap();
    assert!(
        !plain.permissions().readonly(),
        "a restored output may change"
    );
    let records = std::fs::read_dir(work.join(".snakemake/uwe-signatures")).unwrap();
    assert_eq!(records.count(), 2, "the outputs are recorded");
}

/// Runs a Snakefile in the working directory of `folder` with jobs in the shared directory;
/// the folder, the tasks and the error.
fn run(
    folder: tempfile::TempDir,
    snakefile: &str,
    steps: &[(&'static str, Step)],
) -> (tempfile::TempDir, Host, Option<String>) {
    let workdir = folder.path().join("work");
    std::fs::write(workdir.join("Snakefile"), snakefile).expect("a Snakefile");
    let launch = Launch {
        target: workdir,
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let store = folder.path().join("store");
    std::fs::create_dir_all(&store).expect("a store");
    let mut host = Host {
        steps: steps.iter().copied().collect(),
        store,
        tasks: Vec::new(),
        cached: false,
    };
    let execution = Engine::new(&mut host).run("Snakefile", driver.as_mut());
    let error = execution.error.map(|error| error.to_string());
    (folder, host, error)
}

/// As Snakemake 9.27 does, a run whose outputs another run of the folder locked stops before
/// any job, and leaves the lock of the other run; its own lock goes once it ended.
#[test]
fn respects_other_locks() {
    let snakefile = "rule a:\n    output: 'out.txt'\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("a", |folder| {
        std::fs::write(folder.join("out.txt"), "made").unwrap();
        0
    })];
    let folder = folder();
    let locks = folder.path().join("work/.snakemake/locks");
    std::fs::create_dir_all(&locks).unwrap();
    std::fs::write(locks.join("0.output.lock"), "out.txt\n").unwrap();
    let (folder, host, error) = run(folder, snakefile, &steps);
    let error = error.expect("the run fails");
    assert!(error.contains("LockException"), "{error}");
    assert!(host.tasks.is_empty());
    std::fs::remove_file(locks.join("0.output.lock")).unwrap();
    std::fs::write(locks.join("0.output.lock"), "other.txt\n").unwrap();
    let (folder, _host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let names: Vec<String> = std::fs::read_dir(&locks)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        ["0.output.lock"],
        "only the lock of the other run stays"
    );
    assert!(folder.path().join("work/out.txt").is_file());
}

/// A profile with `nolock: true` neither checks nor takes locks, as Snakemake's `--nolock`.
#[test]
fn nolock_skips_locks() {
    let snakefile = "rule a:\n    output: 'out.txt'\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("a", |folder| {
        std::fs::write(folder.join("out.txt"), "made").unwrap();
        0
    })];
    let folder = folder();
    let profile = folder.path().join("work/profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "nolock: true\n").unwrap();
    let locks = folder.path().join("work/.snakemake/locks");
    std::fs::create_dir_all(&locks).unwrap();
    std::fs::write(locks.join("0.output.lock"), "out.txt\n").unwrap();
    let (folder, _host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    assert!(folder.path().join("work/out.txt").is_file());
}

/// As Snakemake 9.27 does, an output that is there with an incomplete record stops the run
/// with an IncompleteFilesException; `rerun-incomplete: true` makes it again, and the record
/// goes.
#[test]
fn stops_on_incomplete() {
    let snakefile = "rule a:\n    output: 'out.txt'\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("a", |folder| {
        std::fs::write(folder.join("out.txt"), "made").unwrap();
        0
    })];
    let folder = folder();
    std::fs::write(folder.path().join("work/out.txt"), "half").unwrap();
    // Snakemake names the record by the URL-safe Base64 of the path.
    let marks = folder.path().join("work/.snakemake/incomplete");
    std::fs::create_dir_all(&marks).unwrap();
    std::fs::write(marks.join("b3V0LnR4dA=="), "{}").unwrap();
    let (folder, host, error) = run(folder, snakefile, &steps);
    let error = error.expect("the run stops");
    assert!(error.contains("IncompleteFilesException"), "{error}");
    assert!(error.contains("out.txt"), "{error}");
    assert!(host.tasks.is_empty());
    let profile = folder.path().join("work/profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "rerun-incomplete: true\n").unwrap();
    let (folder, _host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let text = std::fs::read_to_string(folder.path().join("work/out.txt")).unwrap();
    assert_eq!(text, "made");
    let record = folder
        .path()
        .join("work/.snakemake/incomplete/b3V0LnR4dA==");
    assert!(!record.exists(), "the record is gone");
}

/// A script that this run wrote below `.snakemake` stays while another run of the folder
/// holds the same file, and goes with the last run that holds it.
#[test]
fn keeps_held_scripts() {
    let snakefile = "rule a:\n    output: 'out.txt'\n    script: 'make.py'\n";
    let steps: [(&str, Step); 1] = [("a", |folder| {
        // Another run holds each written script as `hold` does: by a link of its own.
        for entry in std::fs::read_dir(folder.join(".snakemake/scripts")).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name.starts_with("uwe-") && !name.contains(".uwe-") {
                let mut other = path.clone().into_os_string();
                other.push(".uwe-other");
                std::fs::hard_link(&path, other).unwrap();
            }
        }
        std::fs::write(folder.join("out.txt"), "made").unwrap();
        0
    })];
    let folder = folder();
    std::fs::write(folder.path().join("work/make.py"), "print(1)\n").unwrap();
    let (folder, _host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let scripts = folder.path().join("work/.snakemake/scripts");
    let names: Vec<String> = std::fs::read_dir(&scripts)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let script = names.iter().find(|name| name.ends_with("make.py"));
    assert!(
        script.is_some(),
        "the script of the other run stays: {names:?}"
    );
    assert!(
        names
            .iter()
            .all(|name| !name.contains(".uwe-") || name.ends_with("-other"))
    );
}

/// An output of a shadow job whose folder is a link to another file system moves there as
/// `shutil.move` does, by a copy, and the shadow directory goes.
#[test]
fn moves_across_devices() {
    use std::os::unix::fs::MetadataExt;
    let snakefile =
        "rule a:\n    output: 'out/x.txt'\n    shadow: 'minimal'\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("a", |folder| {
        std::fs::write(folder.join("out/x.txt"), "made").unwrap();
        0
    })];
    let folder = folder();
    let other = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("another folder");
    let devices = [folder.path(), other.path()].map(|path| std::fs::metadata(path).unwrap().dev());
    if devices[0] == devices[1] {
        return;
    }
    std::os::unix::fs::symlink(other.path(), folder.path().join("work/out")).unwrap();
    let (folder, _host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    assert_eq!(
        std::fs::read_to_string(other.path().join("x.txt")).unwrap(),
        "made"
    );
    let shadows = std::fs::read_dir(folder.path().join("work/.snakemake/shadow")).unwrap();
    assert_eq!(shadows.count(), 0, "the shadow directory is gone");
}

/// Answers each task from a stored folder with a file, a folder and links to both, as a
/// cache hit of a `directory()` output does.
struct Folders(PathBuf);

impl Executor for Folders {
    fn run(&mut self, attempt: Attempt) -> Running {
        let task = &attempt.task;
        let mut files = Vec::new();
        for (number, output) in task.outputs.iter().enumerate() {
            let location = self.0.join(format!("{}-{number}", task.id));
            std::fs::create_dir_all(location.join("sub")).unwrap();
            std::fs::write(location.join("a.txt"), "a").unwrap();
            std::os::unix::fs::symlink("a.txt", location.join("b.txt")).unwrap();
            std::os::unix::fs::symlink("sub", location.join("s")).unwrap();
            std::os::unix::fs::symlink("/etc/hostname", location.join("out")).unwrap();
            files.push(OutputFile {
                path: output.clone(),
                location: location.to_string_lossy().into_owned(),
                directory: true,
                ..OutputFile::default()
            });
        }
        Running::ended(Ok(Outcome {
            id: task.id,
            files,
            cached: true,
            ..Outcome::default()
        }))
    }
}

/// A stored `directory()` output comes back with its links inside the working directory as
/// links, also those to folders; a link that leads out becomes a copy of what it names.
#[test]
fn restores_folder_links() {
    let folder = folder();
    let work = folder.path().join("work");
    let snakefile = "rule a:\n    output: directory('d')\n    shell: 'unused'\n";
    std::fs::write(work.join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: work.clone(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let mut executor = Folders(folder.path().join("store"));
    let execution = Engine::new(&mut executor).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let link = |name: &str| std::fs::read_link(work.join("d").join(name)).ok();
    assert_eq!(link("b.txt"), Some(PathBuf::from("a.txt")));
    assert_eq!(link("s"), Some(PathBuf::from("sub")));
    assert_eq!(link("out"), None, "a link that leads out is a copy");
    assert!(work.join("d/sub").is_dir());
}

/// As in Snakemake 9.27, outputs may lie outside the working directory, by `..` or by an
/// absolute path: the job gets the folder of each such output, and only that folder.
#[test]
fn writes_outside_outputs() {
    let folder = folder();
    let absolute = folder.path().join("abs/y.txt");
    let snakefile = format!(
        "rule all:\n    input: '../outside/x.txt', '{0}'\nrule a:\n    output: '../outside/x.txt'\n    shell: 'unused'\nrule b:\n    output: '{0}'\n    shell: 'unused'\n",
        absolute.display()
    );
    let steps: [(&str, Step); 2] = [
        ("a", |folder| {
            std::fs::write(folder.join("../outside/x.txt"), "x").unwrap();
            0
        }),
        ("b", |folder| {
            std::fs::write(folder.parent().unwrap().join("abs/y.txt"), "y").unwrap();
            0
        }),
    ];
    let (folder, host, error) = run(folder, &snakefile, &steps);
    assert_eq!(error, None);
    for (step, mounted, output) in [("a", "outside", "outside/x.txt"), ("b", "abs", "abs/y.txt")] {
        let task = host.tasks.iter().find(|task| task.step == step).unwrap();
        let shared: Vec<&str> = (task.inputs.iter())
            .filter(|input| input.writable == Writable::Shared)
            .map(|input| input.path.as_str())
            .collect();
        let mounted = folder.path().join(mounted);
        assert!(shared.contains(&mounted.to_str().unwrap()), "{shared:?}");
        assert_eq!(shared.len(), 2, "the working directory and that folder");
        assert_eq!(task.outputs, [folder.path().join(output).to_string_lossy()]);
    }
}

/// A launch of `snakefile` in the working directory of `folder`, whose jobs share it.
fn shared_driver(folder: &Path, snakefile: &str) -> Box<dyn workflow_graph::Driver> {
    targeted_driver(folder, snakefile, &[])
}

fn targeted_driver(
    folder: &Path,
    snakefile: &str,
    targets: &[&str],
) -> Box<dyn workflow_graph::Driver> {
    let work = folder.join("work");
    std::fs::write(work.join("Snakefile"), snakefile).unwrap();
    let launch = Launch {
        target: work,
        targets: targets.iter().map(|target| target.to_string()).collect(),
        scratch: folder.join("scratch"),
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    snakemake_runtime::driver_with_options(&launch, Default::default(), options).unwrap()
}

/// A run that stops while an `update()` job runs gives the output its content back, as
/// Snakemake does for the jobs it terminates; nothing is left incomplete.
#[test]
fn restores_stopped_updates() {
    let snakefile =
        "rule add:\n    input: 'in.txt'\n    output: update('acc.txt')\n    shell: 'unused'\n";
    let folder = folder();
    let work = folder.path().join("work");
    std::fs::write(work.join("acc.txt"), "first\n").unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let opened = std::fs::File::open(work.join("acc.txt")).unwrap();
    opened.set_modified(hour_ago).unwrap();
    std::fs::write(work.join("in.txt"), "new").unwrap();
    let mut driver = shared_driver(folder.path(), snakefile);
    assert_eq!(driver.start().unwrap().len(), 1);
    std::fs::write(work.join("acc.txt"), "half").unwrap();
    let _ = driver.failed(&workflow_graph::ExecuteError::Cancelled);
    drop(driver);
    let text = std::fs::read_to_string(work.join("acc.txt")).unwrap();
    assert_eq!(text, "first\n");
    assert!(!work.join(".snakemake/backups/acc.txt").exists());
    let marks = std::fs::read_dir(work.join(".snakemake/incomplete")).unwrap();
    assert_eq!(marks.count(), 0);
}

/// The backup of an `update()` job that a killed run left is not overwritten by the half
/// written output: the next job starts from the content of the backup.
#[test]
fn keeps_left_backups() {
    let snakefile =
        "rule add:\n    input: 'in.txt'\n    output: update('acc.txt')\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("add", |folder| {
        let old = std::fs::read_to_string(folder.join("acc.txt")).unwrap();
        std::fs::write(folder.join("acc.txt"), old + "more\n").unwrap();
        0
    })];
    let folder = folder();
    let work = folder.path().join("work");
    std::fs::create_dir_all(work.join(".snakemake/backups")).unwrap();
    std::fs::write(work.join(".snakemake/backups/acc.txt"), "first\n").unwrap();
    std::fs::write(work.join("acc.txt"), "half").unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let opened = std::fs::File::open(work.join("acc.txt")).unwrap();
    opened.set_modified(hour_ago).unwrap();
    std::fs::write(work.join("in.txt"), "new").unwrap();
    let (folder, _host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let text = std::fs::read_to_string(folder.path().join("work/acc.txt")).unwrap();
    assert_eq!(text, "first\nmore\n");
}

/// The source files of the workflow count for the cache key of a shared job too, so that a
/// changed helper script is not a stale stored result.
#[test]
fn keys_workflow_sources() {
    let snakefile = "rule a:\n    output: 'out.txt'\n    script: 'scripts/run.py'\n";
    let steps: [(&str, Step); 1] = [("a", |folder| {
        std::fs::write(folder.join("out.txt"), "made").unwrap();
        0
    })];
    let folder = folder();
    let scripts = folder.path().join("work/scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("run.py"), "print(1)\n").unwrap();
    std::fs::write(scripts.join("helper.sh"), "echo help\n").unwrap();
    let (folder, host, error) = run(folder, snakefile, &steps);
    assert_eq!(error, None);
    let helper = folder.path().join("work/scripts/helper.sh");
    let task = host.tasks.iter().find(|task| task.step == "a").unwrap();
    let keyed = (task.inputs.iter()).find(|input| Path::new(&input.source) == helper);
    assert_eq!(
        keyed.map(|input| input.writable),
        Some(Writable::No),
        "{:?}",
        task.inputs
    );
}

/// An `update()` output given with `..` keeps its backup below `.snakemake/backups`, the
/// task names it without `..`, and a failed job gives it its content back.
#[test]
fn backs_up_outside() {
    let snakefile =
        "rule add:\n    input: 'in.txt'\n    output: update('../acc.txt')\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("add", |folder| {
        let backup = folder
            .join(".snakemake/backups")
            .read_dir()
            .unwrap()
            .count();
        std::fs::write(folder.join("../acc.txt"), format!("half {backup}")).unwrap();
        1
    })];
    let folder = folder();
    let acc = folder.path().join("acc.txt");
    std::fs::write(&acc, "first\n").unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::open(&acc)
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
    std::fs::write(folder.path().join("work/in.txt"), "new").unwrap();
    let (folder, host, error) = run(folder, snakefile, &steps);
    assert!(error.is_some());
    let task = host.tasks.iter().find(|task| task.step == "add").unwrap();
    let paths: Vec<&str> = task
        .inputs
        .iter()
        .map(|input| input.path.as_str())
        .collect();
    assert!(paths.iter().all(|path| !path.contains("..")), "{paths:?}");
    let text = std::fs::read_to_string(folder.path().join("acc.txt")).unwrap();
    assert_eq!(text, "first\n");
    assert!(!folder.path().join("work/.snakemake/acc.txt").exists());
}

/// A failed job gives an `update()` output that is a link its content back through the
/// link, as `shutil.copy` does: the link stays, and its file holds the old content.
#[test]
fn restores_through_links() {
    let snakefile =
        "rule add:\n    input: 'in.txt'\n    output: update('acc.txt')\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("add", |folder| {
        std::fs::write(folder.join("acc.txt"), "half").unwrap();
        1
    })];
    let folder = folder();
    let work = folder.path().join("work");
    std::fs::write(work.join("data.txt"), "first\n").unwrap();
    std::os::unix::fs::symlink("data.txt", work.join("acc.txt")).unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::open(work.join("data.txt"))
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
    // The link itself is old too, as Snakemake compares the times of links.
    let old = rustix::fs::Timespec {
        tv_sec: 1_000_000_000,
        tv_nsec: 0,
    };
    let times = rustix::fs::Timestamps {
        last_access: old,
        last_modification: old,
    };
    let flags = rustix::fs::AtFlags::SYMLINK_NOFOLLOW;
    rustix::fs::utimensat(rustix::fs::CWD, work.join("acc.txt"), &times, flags).unwrap();
    std::fs::write(work.join("in.txt"), "new").unwrap();
    let (folder, _host, error) = run(folder, snakefile, &steps);
    assert!(error.is_some());
    let work = folder.path().join("work");
    assert!(
        std::fs::symlink_metadata(work.join("acc.txt"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(work.join("data.txt")).unwrap(),
        "first\n"
    );
}

/// A `workdir:` directive moves the shared directory, wherever the run starts: every job
/// runs there, and its scripts are read in place instead of copied elsewhere.
#[test]
fn follows_workdir_directive() {
    let snakefile = "workdir: workflow.basedir\nrule all:\n    input: 'out/b.txt'\nrule a:\n    output: 'out/a.txt'\n    script: 'scripts/run.py'\nrule b:\n    input: 'out/a.txt'\n    output: 'out/b.txt'\n    shell: 'unused'\n";
    let steps: [(&str, Step); 2] = [
        ("a", |folder| {
            std::fs::write(folder.join("out/a.txt"), "a\n").unwrap();
            0
        }),
        ("b", |folder| {
            let a = std::fs::read_to_string(folder.join("out/a.txt")).unwrap();
            std::fs::write(folder.join("out/b.txt"), a).unwrap();
            0
        }),
    ];
    let folder = folder();
    let flow = folder.path().join("work/flow");
    std::fs::create_dir_all(flow.join("scripts")).unwrap();
    std::fs::write(flow.join("scripts/run.py"), "print(1)\n").unwrap();
    std::fs::write(flow.join("hello.smk"), snakefile).unwrap();
    // The run starts in the folder of the tests, not in the folder of the Snakefile.
    let launch = Launch {
        target: flow.join("hello.smk"),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let store = folder.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let mut host = Host {
        steps: steps.iter().copied().collect(),
        store,
        tasks: Vec::new(),
        cached: false,
    };
    let execution = Engine::new(&mut host).run("hello.smk", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    assert_eq!(
        std::fs::read_to_string(flow.join("out/b.txt")).unwrap(),
        "a\n"
    );
    for task in &host.tasks {
        assert_eq!(task.workdir.as_deref(), flow.to_str(), "{}", task.step);
    }
    let script = flow.join("scripts/run.py");
    let task = host.tasks.iter().find(|task| task.step == "a").unwrap();
    let read = (task.inputs.iter()).find(|input| input.path.ends_with("scripts/run.py"));
    assert_eq!(
        read.map(|input| Path::new(&input.path)),
        Some(script.as_path())
    );
}

/// Writes a file of the working directory that last changed `hours` ago.
fn aged(work: &Path, name: &str, text: &str, hours: u64) {
    std::fs::write(work.join(name), text).unwrap();
    let time = std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600);
    let opened = std::fs::File::options().write(true).open(work.join(name));
    opened.unwrap().set_modified(time).unwrap();
}

/// Writes `text` into the one output of the running task of `step` and ends the task well;
/// the next tasks join `tasks`.
fn end(
    driver: &mut dyn workflow_graph::Driver,
    tasks: &mut Vec<workflow_graph::Task>,
    step: &str,
    text: &str,
) {
    try_end(driver, tasks, step, text).unwrap();
}

fn try_end(
    driver: &mut dyn workflow_graph::Driver,
    tasks: &mut Vec<workflow_graph::Task>,
    step: &str,
    text: &str,
) -> Result<(), workflow_graph::DriverError> {
    let position = tasks.iter().position(|task| task.step == step);
    let task = tasks.remove(position.expect("a running task"));
    std::fs::write(&task.outputs[0], text).unwrap();
    let file = OutputFile {
        path: task.outputs[0].clone(),
        location: task.outputs[0].clone(),
        ..OutputFile::default()
    };
    let outcome = Outcome {
        id: task.id,
        files: vec![file],
        ..Outcome::default()
    };
    tasks.extend(driver.complete(outcome)?);
    Ok(())
}

/// The steps of the running tasks in the order of their names.
fn steps(tasks: &[workflow_graph::Task]) -> Vec<&str> {
    let mut steps: Vec<_> = tasks.iter().map(|task| task.step.as_str()).collect();
    steps.sort_unstable();
    steps
}

/// A checkpoint `pick`, and `agg` whose input function reads which file it picked.
const PICK: &str = r#"
def chosen(wildcards):
    return open(checkpoints.pick.get().output[0]).read().strip()
checkpoint pick:
    output: "choice.txt"
    shell: "unused"
rule agg:
    input: chosen
    output: "agg.txt"
    shell: "unused"
"#;

/// A job that runs while a checkpoint ends stays unfinished in the new plan, as Snakemake
/// 9.27 keeps the reason of a job: no job starts on its half written output.
#[test]
fn waits_for_running() {
    let snakefile = format!(
        r#"
rule all:
    input: "sorted.txt", "agg.txt"
rule align:
    input: "raw.txt"
    output: "aligned.txt"
    shell: "unused"
rule sort:
    input: "aligned.txt"
    output: "sorted.txt"
    shell: "unused"
{PICK}"#
    );
    let folder = folder();
    let work = folder.path().join("work");
    aged(&work, "raw.txt", "raw", 1);
    let mut driver = shared_driver(folder.path(), &snakefile);
    let mut tasks = driver.start().unwrap();
    assert_eq!(steps(&tasks), ["align", "pick"]);
    // The running job wrote a part that no user may change, like a copy of such a file.
    std::fs::write(work.join("aligned.txt"), "half").unwrap();
    let mut permissions = std::fs::metadata(work.join("aligned.txt"))
        .unwrap()
        .permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(work.join("aligned.txt"), permissions).unwrap();
    end(driver.as_mut(), &mut tasks, "pick", "raw.txt");
    assert_eq!(steps(&tasks), ["agg", "align"]);
    std::fs::remove_file(work.join("aligned.txt")).unwrap();
    end(driver.as_mut(), &mut tasks, "align", "whole");
    assert_eq!(steps(&tasks), ["agg", "sort"]);
}

/// A temporary file that an earlier run left stays while a job reads it, also when a
/// checkpoint ended meanwhile and the output of the job is there already.
#[test]
fn keeps_running_inputs() {
    let snakefile = format!(
        r#"
rule all:
    input: "one.txt", "two.txt", "agg.txt"
rule map:
    input: "raw.txt"
    output: temp("x.bam")
    shell: "unused"
rule one:
    input: "x.bam"
    output: "one.txt"
    shell: "unused"
rule two:
    input: "x.bam"
    output: "two.txt"
    shell: "unused"
{PICK}"#
    );
    let folder = folder();
    let work = folder.path().join("work");
    aged(&work, "raw.txt", "raw", 2);
    aged(&work, "x.bam", "bam", 1);
    let mut driver = shared_driver(folder.path(), &snakefile);
    let mut tasks = driver.start().unwrap();
    assert_eq!(steps(&tasks), ["one", "pick", "two"]);
    std::fs::write(work.join("one.txt"), "half").unwrap();
    end(driver.as_mut(), &mut tasks, "pick", "raw.txt");
    end(driver.as_mut(), &mut tasks, "two", "two");
    assert!(work.join("x.bam").exists(), "a running job reads it");
    end(driver.as_mut(), &mut tasks, "one", "one");
    assert!(!work.join("x.bam").exists(), "no job reads it anymore");
}

/// `rerun-incomplete` makes an incomplete output again also when its job still waits for
/// resources while a checkpoint ends.
#[test]
fn keeps_incomplete_reasons() {
    let snakefile = format!(
        r#"
rule all:
    input: "first.txt", "sorted.txt", "agg.txt"
rule first:
    output: "first.txt"
    priority: 5
    resources: slots=1
    shell: "unused"
rule align:
    input: "raw.txt"
    output: "aligned.txt"
    resources: slots=1
    shell: "unused"
rule sort:
    input: "aligned.txt"
    output: "sorted.txt"
    shell: "unused"
{PICK}"#
    );
    let folder = folder();
    let work = folder.path().join("work");
    aged(&work, "raw.txt", "raw", 2);
    aged(&work, "aligned.txt", "half", 1);
    let marks = work.join(".snakemake/incomplete");
    std::fs::create_dir_all(&marks).unwrap();
    // Snakemake names the record by the URL-safe Base64 of the path.
    std::fs::write(marks.join("YWxpZ25lZC50eHQ="), "{}").unwrap();
    let profile = work.join("profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    let settings = "rerun-incomplete: true\nresources:\n  slots: 1\n";
    std::fs::write(profile.join("config.yaml"), settings).unwrap();
    let mut driver = shared_driver(folder.path(), &snakefile);
    let mut tasks = driver.start().unwrap();
    assert_eq!(steps(&tasks), ["first", "pick"]);
    end(driver.as_mut(), &mut tasks, "pick", "raw.txt");
    assert_eq!(steps(&tasks), ["agg", "first"]);
    end(driver.as_mut(), &mut tasks, "first", "first");
    assert_eq!(steps(&tasks), ["agg", "align"]);
}

/// The folder of a run whose `aligned.txt` is incomplete by a record in `marks`.
fn half_aligned(marks: &str, settings: &str) -> tempfile::TempDir {
    let folder = folder();
    let work = folder.path().join("work");
    aged(&work, "raw.txt", "raw", 2);
    aged(&work, "aligned.txt", "half", 1);
    let marks = work.join(".snakemake").join(marks);
    std::fs::create_dir_all(&marks).unwrap();
    // Snakemake names the record by the URL-safe Base64 of the path.
    std::fs::write(marks.join("YWxpZ25lZC50eHQ="), "{}").unwrap();
    let profile = work.join("profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), settings).unwrap();
    folder
}

/// `rerun-incomplete` cannot make a file again whose rule `allowed-rules` excludes, so the file
/// stops the run when a job will read it or the target asks for it.
#[test]
fn stops_unmade_incomplete() {
    // The record of a job of Snakemake, and the one of uwe for a delivery that did not end.
    for marks in ["incomplete", "uwe-incomplete"] {
        for (asked, allowed, expected) in [
            (
                r#""sorted.txt", "agg.txt""#,
                "all, sort, pick, agg",
                "\naligned.txt",
            ),
            (r#""sorted.txt", "agg.txt""#, "all, pick, agg", "pick"),
            (r#""aligned.txt""#, "all, pick, agg", "\naligned.txt"),
        ] {
            let snakefile = format!(
                r#"
rule all:
    input: {asked}
rule align:
    input: "raw.txt"
    output: "aligned.txt"
    shell: "unused"
rule sort:
    input: "aligned.txt"
    output: "sorted.txt"
    shell: "unused"
{PICK}"#
            );
            let settings = format!("rerun-incomplete: true\nallowed-rules: [{allowed}]\n");
            let folder = half_aligned(marks, &settings);
            let started = shared_driver(folder.path(), &snakefile).start();
            let message =
                started.map_or_else(|error| error.message, |tasks| steps(&tasks).join(" "));
            let stops = message.contains("IncompleteFilesException");
            assert!(
                stops == (expected != "pick") && message.ends_with(expected),
                "{marks}, {asked}, {allowed}: {message}"
            );
        }
    }
}

/// The same file stops the run when only a checkpoint brings its job into the plan, or shows
/// that a job reads it while the input of its own rule is gone.
#[test]
fn stops_picked_incomplete() {
    let snakefile = format!(
        r#"
rule all:
    input: "agg.txt"
rule align:
    input: "raw.txt"
    output: "aligned.txt"
    shell: "unused"
{PICK}"#
    );
    for marks in ["incomplete", "uwe-incomplete"] {
        for (rerun, gone) in [(false, false), (true, false), (false, true), (true, true)] {
            let settings = format!("rerun-incomplete: {rerun}\nallowed-rules: [all, pick, agg]\n");
            let folder = half_aligned(marks, &settings);
            if gone {
                std::fs::remove_file(folder.path().join("work/raw.txt")).unwrap();
            }
            let mut driver = shared_driver(folder.path(), &snakefile);
            let mut tasks = driver.start().unwrap();
            assert_eq!(steps(&tasks), ["pick"]);
            let ended = try_end(driver.as_mut(), &mut tasks, "pick", "aligned.txt");
            let message = ended.map_or_else(|error| error.message, |()| steps(&tasks).join(" "));
            let stops = message.contains("IncompleteFilesException");
            assert!(stops, "{marks}, {rerun}, {gone}: {message}");
        }
    }
}

/// An incomplete file that no job can make again, as the input of its rule is gone, stops the
/// run when a job will read it or the target asks for it, and only then.
#[test]
fn stops_orphaned_incomplete() {
    for (asked, sorted, stops) in [
        ("sorted.txt", false, true),
        ("sorted.txt", true, false),
        ("aligned.txt", false, true),
    ] {
        let snakefile = format!(
            r#"
rule all:
    input: "{asked}"
rule align:
    input: "raw.txt"
    output: "aligned.txt"
    shell: "unused"
rule sort:
    input: "aligned.txt"
    output: "sorted.txt"
    shell: "unused"
"#
        );
        for marks in ["incomplete", "uwe-incomplete"] {
            let folder = half_aligned(marks, "rerun-incomplete: true\n");
            let work = folder.path().join("work");
            std::fs::remove_file(work.join("raw.txt")).unwrap();
            if sorted {
                aged(&work, "sorted.txt", "sorted", 0);
            }
            let started = shared_driver(folder.path(), &snakefile).start();
            let message =
                started.map_or_else(|error| error.message, |tasks| steps(&tasks).join(" "));
            let stopped = message.contains("IncompleteFilesException");
            assert_eq!(stopped, stops, "{marks}, {asked}, {sorted}: {message}");
        }
    }
}

/// A job that only a checkpoint shows is checked as the jobs of the first plan are.
#[test]
fn checks_revealed_jobs() {
    let snakefile = format!(
        r#"
rule all:
    input: "agg.txt"
rule align:
    input: "raw.txt"
    output: "aligned.txt"
    shell: "unused"
{PICK}"#
    );
    for (marks, rerun, expected) in [
        ("incomplete", false, "IncompleteFilesException"),
        ("incomplete", true, "align"),
        ("uwe-incomplete", false, "align"),
    ] {
        let folder = half_aligned(marks, &format!("rerun-incomplete: {rerun}\n"));
        let mut driver = shared_driver(folder.path(), &snakefile);
        let mut tasks = driver.start().unwrap();
        assert_eq!(steps(&tasks), ["pick"]);
        let ended = try_end(driver.as_mut(), &mut tasks, "pick", "aligned.txt");
        let message = ended.map_or_else(|error| error.message, |()| steps(&tasks).join(" "));
        assert!(message.starts_with(expected), "{marks}, {rerun}: {message}");
    }
}

/// With `rerun-incomplete`, an incomplete file of an excluded rule stops nothing while no job
/// will read it, as its reader has a newer result.
#[test]
fn passes_unread_incomplete() {
    let snakefile = format!(
        r#"
rule all:
    input: "sorted.txt", "agg.txt"
rule align:
    input: "raw.txt"
    output: "aligned.txt"
    shell: "unused"
rule sort:
    input: "aligned.txt"
    output: "sorted.txt"
    shell: "unused"
{PICK}"#
    );
    for marks in ["incomplete", "uwe-incomplete"] {
        let settings = "rerun-incomplete: true\nallowed-rules: [all, sort, pick, agg]\n";
        let folder = half_aligned(marks, settings);
        aged(&folder.path().join("work"), "sorted.txt", "sorted", 0);
        let started = shared_driver(folder.path(), &snakefile).start();
        let message = started.map_or_else(|error| error.message, |tasks| steps(&tasks).join(" "));
        assert_eq!(message, "pick", "{marks}");
    }
}

/// The incomplete file of a checkpoint that `allowed-rules` excludes stops the run as well,
/// though only the input function of a job reads it.
#[test]
fn stops_unmade_checkpoint() {
    let snakefile = format!("rule all:\n    input: \"agg.txt\"\n{PICK}");
    let settings = "rerun-incomplete: true\nallowed-rules: [all, agg]\n";
    let folder = half_aligned("incomplete", settings);
    let work = folder.path().join("work");
    aged(&work, "choice.txt", "raw.txt", 1);
    let started = shared_driver(folder.path(), &snakefile).start();
    assert_eq!(steps(&started.unwrap()), ["agg"], "a whole file");
    std::fs::write(work.join(".snakemake/incomplete/Y2hvaWNlLnR4dA=="), "{}").unwrap();
    let started = shared_driver(folder.path(), &snakefile).start();
    let message = started.map_or_else(|error| error.message, |tasks| steps(&tasks).join(" "));
    assert!(message.ends_with("\nchoice.txt"), "{message}");
}

/// The same for an output of the checkpoint that is not its first one.
#[test]
fn stops_later_output() {
    let settings = "rerun-incomplete: true\nallowed-rules: [all, agg]\n";
    let pick = PICK.replace("output[0]", "output[1]");
    let pick = pick.replace(r#""choice.txt""#, r#""first.txt", "choice.txt""#);
    // A target without outputs has nothing to run, though it asks for what the checkpoint names.
    for (asked, runs) in [("\"agg.txt\"", &["agg"][..]), ("chosen", &[])] {
        let snakefile = format!("{pick}rule all:\n    input: {asked}\n");
        let folder = half_aligned("incomplete", settings);
        let work = folder.path().join("work");
        aged(&work, "first.txt", "whole", 1);
        aged(&work, "choice.txt", "raw.txt", 1);
        let start = || targeted_driver(folder.path(), &snakefile, &["all"]).start();
        assert_eq!(steps(&start().unwrap()), runs, "a whole file");
        std::fs::write(work.join(".snakemake/incomplete/Y2hvaWNlLnR4dA=="), "{}").unwrap();
        let message = start().map_or_else(|error| error.message, |tasks| steps(&tasks).join(" "));
        assert!(message.ends_with("\nchoice.txt"), "{asked}: {message}");
    }
}

/// A target that names an excluded rule asks for its incomplete file, too.
#[test]
fn stops_unmade_target() {
    let align =
        "rule align:\n    input: \"raw.txt\"\n    output: \"aligned.txt\"\n    shell: \"unused\"\n";
    let snakefile = format!("{align}{PICK}");
    for marks in ["incomplete", "uwe-incomplete"] {
        let settings = "rerun-incomplete: true\nallowed-rules: [pick, agg]\n";
        let folder = half_aligned(marks, settings);
        let started = targeted_driver(folder.path(), &snakefile, &["align"]).start();
        let message = started.map_or_else(|error| error.message, |tasks| steps(&tasks).join(" "));
        assert!(message.ends_with("\naligned.txt"), "{marks}: {message}");
    }
}

/// A machine retry that cannot clean the folder leaves the file from before the job, which the
/// failed run then gives back.
#[test]
fn keeps_retry_backup() {
    use std::os::unix::fs::PermissionsExt;

    let snakefile = "rule add:\n    input: 'in.txt'\n    output: update('acc.txt'), directory('made')\n    shell: 'unused'\n";
    let folder = folder();
    let work = folder.path().join("work");
    aged(&work, "acc.txt", "first\n", 1);
    std::fs::write(work.join("in.txt"), "new").unwrap();
    let mut driver = shared_driver(folder.path(), snakefile);
    let tasks = driver.start().unwrap();
    std::fs::write(work.join("acc.txt"), "half").unwrap();
    std::fs::create_dir_all(work.join("made")).unwrap();
    std::fs::write(work.join("made/x.txt"), "part").unwrap();
    let access = |mode| std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(work.join("made"), access(0o555)).unwrap();
    let ready = driver.prepare_retry(tasks[0].id);
    std::fs::set_permissions(work.join("made"), access(0o755)).unwrap();
    // The administrator of a machine may delete the file nevertheless.
    assert!(ready.is_err() || !work.join("made").exists());
    let _ = driver.failed(&workflow_graph::ExecuteError::Cancelled);
    drop(driver);
    let text = std::fs::read_to_string(work.join("acc.txt")).unwrap();
    assert_eq!(text, "first\n");
}

/// A machine retry fills the shadow folder of each job again, from the inputs of that job.
#[test]
fn refills_retry_shadows() {
    for (mode, group) in [
        ("minimal", ""),
        ("copy-minimal", ""),
        ("shallow", ""),
        ("full", ""),
        ("minimal", "    group: 'work'\n"),
    ] {
        let snakefile = format!(
            r#"
rule all:
    input: "two.txt"
rule one:
    input: "in.txt"
    output: "one.txt"
    shadow: "{mode}"
{group}    shell: "unused"
rule two:
    input: "one.txt", "raw.txt"
    output: "two.txt"
    shadow: "{mode}"
{group}    shell: "unused"
"#
        );
        let folder = folder();
        let work = folder.path().join("work");
        aged(&work, "in.txt", "in", 1);
        aged(&work, "raw.txt", "raw", 1);
        let shadows = || {
            let names = |folder: &Path| -> std::collections::BTreeSet<PathBuf> {
                (std::fs::read_dir(folder)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()))
                .collect()
            };
            let folders = names(&work.join(".snakemake/shadow"));
            (folders.iter().map(|folder| names(folder))).collect::<Vec<_>>()
        };
        let mut driver = shared_driver(folder.path(), &snakefile);
        let tasks = driver.start().unwrap();
        assert_eq!(tasks.len(), 1, "{mode}");
        let before = shadows();
        assert_eq!(before.len(), if group.is_empty() { 1 } else { 2 }, "{mode}");
        let first = before[0].iter().next().and_then(|path| path.parent());
        std::fs::write(first.unwrap().join("part.txt"), "part").unwrap();
        driver.prepare_retry(tasks[0].id).unwrap();
        assert_eq!(shadows(), before, "{mode}, {group}");
    }
}

/// A checkpoint ends while one reader of an up to date file runs and another one waits: the
/// new plan has the job of that file once, and a temporary file stays for the second reader.
#[test]
fn plans_producers_once() {
    let snakefile = format!(
        r#"
rule all:
    input: "one.txt", "two.txt", "agg.txt"
rule map:
    input: "raw.txt"
    output: temp("x.bam")
    shell: "unused"
rule one:
    input: "x.bam"
    output: "one.txt"
    shell: "unused"
rule slow:
    output: "slow.txt"
    shell: "unused"
rule two:
    input: "x.bam", "slow.txt"
    output: "two.txt"
    shell: "unused"
{PICK}"#
    );
    let folder = folder();
    let work = folder.path().join("work");
    aged(&work, "raw.txt", "raw", 2);
    aged(&work, "x.bam", "bam", 1);
    let mut driver = shared_driver(folder.path(), &snakefile);
    let mut tasks = driver.start().unwrap();
    assert_eq!(steps(&tasks), ["one", "pick", "slow"]);
    end(driver.as_mut(), &mut tasks, "pick", "raw.txt");
    end(driver.as_mut(), &mut tasks, "one", "one");
    assert!(work.join("x.bam").exists(), "a waiting job reads it");
    end(driver.as_mut(), &mut tasks, "slow", "slow");
    assert_eq!(steps(&tasks), ["agg", "two"]);
    end(driver.as_mut(), &mut tasks, "two", "two");
    assert!(!work.join("x.bam").exists(), "no job reads it anymore");
}

/// A checkpoint asks for a removed second output of an up to date job while another job reads
/// the first one: the job runs again only after its reader, since it removes its outputs.
#[test]
fn spares_running_readers() {
    let snakefile = format!(
        r#"
rule all:
    input: "read.txt", "agg.txt"
rule make:
    input: "raw.txt"
    output: "data.txt", temp("side.txt")
    shell: "unused"
rule read:
    input: "data.txt"
    output: "read.txt"
    shell: "unused"
{PICK}"#
    );
    let folder = folder();
    let work = folder.path().join("work");
    aged(&work, "raw.txt", "raw", 2);
    aged(&work, "data.txt", "data", 1);
    let mut driver = shared_driver(folder.path(), &snakefile);
    let mut tasks = driver.start().unwrap();
    assert_eq!(steps(&tasks), ["pick", "read"]);
    end(driver.as_mut(), &mut tasks, "pick", "side.txt");
    assert_eq!(steps(&tasks), ["read"]);
    assert!(work.join("data.txt").exists(), "a running job reads it");
    end(driver.as_mut(), &mut tasks, "read", "read");
    assert_eq!(steps(&tasks), ["make"]);
}

#[test]
fn cleans_machine_retry() {
    use std::io::Write;
    use std::time::Duration;
    use workflow_graph::ExecuteError;

    struct FlakyHost {
        store: PathBuf,
        seen: u32,
    }

    impl Executor for FlakyHost {
        fn run(&mut self, attempt: Attempt) -> Running {
            let task = &attempt.task;
            if task.step != "append" {
                return Running::ended(Ok(Outcome {
                    id: task.id,
                    exit_code: 0,
                    ..Outcome::default()
                }));
            }
            self.seen += 1;
            let work = PathBuf::from(task.workdir.clone().unwrap_or_default());
            let mut out = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(work.join("out.txt"))
                .expect("opens output");
            writeln!(out, "line").expect("writes output");
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(work.join("run.log"))
                .expect("opens log");
            writeln!(log, "log").expect("writes log");
            if self.seen == 1 {
                return Running::ended(Err(ExecuteError::Machine {
                    task: task.name.clone(),
                    message: "lost machine".into(),
                }));
            }
            let mut files = Vec::new();
            for output in &task.outputs {
                let path = Path::new(output.trim_end_matches('/'));
                let location = self.store.join(format!("{}-{}", task.id, files.len()));
                std::fs::copy(path, &location).expect("copies output");
                files.push(OutputFile {
                    path: output.clone(),
                    location: location.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                });
            }
            Running::ended(Ok(Outcome {
                id: task.id,
                exit_code: 0,
                files,
                ..Outcome::default()
            }))
        }
    }

    let snakefile = r#"
rule all:
    input: "out.txt"
rule append:
    output: "out.txt"
    log: "run.log"
    shell: "echo line >> {output}"
"#;
    let folder = folder();
    let work = folder.path().join("work");
    let store = folder.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let mut driver = shared_driver(folder.path(), snakefile);
    let mut host = FlakyHost { store, seen: 0 };
    Engine::new(&mut host)
        .retry_delay(Duration::ZERO)
        .run("Snakefile", driver.as_mut())
        .into_result()
        .expect("retries and succeeds");
    assert_eq!(host.seen, 2);
    assert_eq!(
        std::fs::read_to_string(work.join("out.txt")).unwrap(),
        "line\n"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("run.log")).unwrap(),
        "log\n"
    );
}

/// A retry that cannot start, as the input of the job is gone, leaves an `update()` output with
/// its content from before the job.
#[test]
fn keeps_unstarted_updates() {
    let snakefile = "rule add:\n    input: 'in.txt'\n    output: update('acc.txt')\n    retries: 1\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("add", |folder| {
        std::fs::write(folder.join("acc.txt"), "half").unwrap();
        std::fs::remove_file(folder.join("in.txt")).unwrap();
        1
    })];
    let folder = folder();
    let acc = folder.path().join("work/acc.txt");
    std::fs::write(&acc, "first").unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let file = std::fs::File::open(&acc).unwrap();
    file.set_modified(hour_ago).unwrap();
    std::fs::write(folder.path().join("work/in.txt"), "new").unwrap();
    let (folder, host, error) = run(folder, snakefile, &steps);
    assert!(error.is_some(), "the job fails");
    assert_eq!(host.tasks.len(), 1, "the retry does not start");
    let work = folder.path().join("work");
    let text = std::fs::read_to_string(work.join("acc.txt")).unwrap();
    assert_eq!(text, "first");
    assert!(!work.join(".snakemake/backups/acc.txt").exists());
}

/// A repeated benchmark backs up `update()` outputs once before the first run, so a failed
/// second run removes a newly created file or restores the content from before the first run.
#[test]
fn restores_repeated_updates() {
    let snakefile = "rule add:\n    input: 'in.txt'\n    output: update('acc.txt')\n    benchmark: repeat('times.tsv', 3)\n    shell: 'unused'\n";
    let steps: [(&str, Step); 1] = [("add", |folder| {
        let marker = folder.join("seen");
        if !marker.exists() {
            std::fs::write(&marker, "1").unwrap();
            std::fs::write(folder.join("acc.txt"), "first").unwrap();
            0
        } else {
            std::fs::write(folder.join("acc.txt"), "half").unwrap();
            1
        }
    })];
    for initial in [None, Some("before")] {
        let folder = folder();
        let acc = folder.path().join("work/acc.txt");
        if let Some(before) = initial {
            std::fs::write(&acc, before).unwrap();
            let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
            std::fs::File::open(&acc)
                .unwrap()
                .set_modified(hour_ago)
                .unwrap();
        }
        std::fs::write(folder.path().join("work/in.txt"), "new").unwrap();
        let (folder, host, error) = run(folder, snakefile, &steps);
        assert!(error.is_some(), "{initial:?}: the second run fails");
        assert_eq!(host.tasks.len(), 2, "{initial:?}");
        let work = folder.path().join("work");
        match initial {
            None => assert!(!work.join("acc.txt").exists(), "half made file kept"),
            Some(before) => assert_eq!(
                std::fs::read_to_string(work.join("acc.txt")).unwrap(),
                before
            ),
        }
        assert!(!work.join(".snakemake/backups/acc.txt").exists());
    }
}

/// A stale benchmark file in the shared working directory is removed before a new run so the
/// run writes fresh measurements instead of keeping the old numbers.
#[test]
fn replaces_stale_benchmark() {
    struct LocalHost(PathBuf);
    impl Executor for LocalHost {
        fn run(&mut self, attempt: Attempt) -> Running {
            let task = &attempt.task;
            let folder = PathBuf::from(task.workdir.clone().unwrap_or_default());
            std::fs::write(folder.join("out.txt"), "new\n").unwrap();
            let mut files = Vec::new();
            for output in &task.outputs {
                let path = Path::new(output.trim_end_matches('/'));
                let Ok(metadata) = std::fs::metadata(path) else {
                    continue;
                };
                let location = self.0.join(format!("{}-{}", task.id, files.len()));
                if metadata.is_file() {
                    std::fs::copy(path, &location).unwrap();
                }
                files.push(OutputFile {
                    path: output.clone(),
                    location: location.to_string_lossy().into_owned(),
                    directory: metadata.is_dir(),
                    ..OutputFile::default()
                });
            }
            let started = std::time::SystemTime::UNIX_EPOCH;
            let ended = started + std::time::Duration::from_secs(2);
            Running::ended(Ok(Outcome {
                id: task.id,
                files,
                started: Some(started),
                ended: Some(ended),
                ..Outcome::default()
            }))
        }

        fn files(&self) -> Option<std::sync::Arc<dyn workflow_graph::Files>> {
            Some(std::sync::Arc::new(workflow_graph::LocalFiles))
        }
    }

    let folder = folder();
    let work = folder.path().join("work");
    std::fs::write(
        work.join("Snakefile"),
        "rule make:\n    output: 'out.txt'\n    benchmark: 'times.tsv'\n    shell: 'unused'\n",
    )
    .unwrap();
    std::fs::write(work.join("times.tsv"), "s\told\n99.00\tstale\n").unwrap();
    let launch = Launch {
        target: work.clone(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let store = folder.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let mut host = LocalHost(store);
    let execution = Engine::new(&mut host).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let text = std::fs::read_to_string(work.join("times.tsv")).unwrap();
    assert!(!text.contains("stale"), "{text}");
    assert!(text.contains("\n2.00\t"), "{text}");
}

/// A failing forced rerun in the shared working directory keeps the old benchmark file.
#[test]
fn keeps_failed_benchmark() {
    let folder = folder();
    let work = folder.path().join("work");
    std::fs::write(
        work.join("Snakefile"),
        "rule make:\n    output: 'out.txt'\n    benchmark: 'times.tsv'\n    shell: 'unused'\n",
    )
    .unwrap();
    std::fs::write(work.join("out.txt"), "old\n").unwrap();
    std::fs::write(work.join("times.tsv"), "s\told\n99.00\tstale\n").unwrap();
    let launch = Launch {
        target: work.clone(),
        scratch: folder.path().join("scratch"),
        forceall: true,
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let store = folder.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let steps: [(&str, Step); 1] = [("make", |_| 1)];
    let mut host = Host {
        steps: steps.into_iter().collect(),
        store,
        tasks: Vec::new(),
        cached: false,
    };
    let execution = Engine::new(&mut host).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_some());
    assert_eq!(
        std::fs::read_to_string(work.join("times.tsv")).expect("old benchmark kept"),
        "s\told\n99.00\tstale\n"
    );
}

/// Releasing a temporary plain file output in the shared directory leaves a non-empty user
/// folder of that name alone, while `temp(directory())` still removes its folder.
#[test]
fn keeps_shared_folder() {
    let snakefile = r#"
rule all:
    input: "out.txt"
rule make_tmp:
    output: temp("tmp")
    shell: "unused"
rule make_dir:
    output: temp(directory("d"))
    shell: "unused"
rule server:
    output: service("ready")
    shell: "unused"
rule consume:
    input: "tmp", "d", "ready"
    output: "out.txt"
    shell: "unused"
"#;
    let folder = folder();
    let work = folder.path().join("work");
    for name in ["tmp", "ready"] {
        std::fs::create_dir(work.join(name)).unwrap();
        std::fs::write(work.join(name).join("keep.txt"), "important\n").unwrap();
    }
    let steps: [(&str, Step); 2] = [
        ("make_dir", |folder| {
            std::fs::create_dir_all(folder.join("d")).unwrap();
            std::fs::write(folder.join("d/inner.txt"), "temp\n").unwrap();
            0
        }),
        ("consume", |folder| {
            std::fs::write(folder.join("out.txt"), "done\n").unwrap();
            0
        }),
    ];
    let (folder, host, error) = run(folder, snakefile, &steps);
    assert!(error.is_none(), "{error:?}");
    let ran: Vec<&str> = host.tasks.iter().map(|task| task.step.as_str()).collect();
    assert_eq!(ran, ["make_dir", "consume", "all"]);
    let work = folder.path().join("work");
    for kept in ["tmp/keep.txt", "ready/keep.txt"] {
        assert_eq!(
            std::fs::read_to_string(work.join(kept)).expect(kept),
            "important\n"
        );
    }
    assert!(!work.join("d").exists(), "temp directory removed");
}

/// A downstream rule in a shared working directory that reads a benchmark file during
/// preparation sees the new measurement of a forced rerun, not the earlier run's numbers.
#[test]
fn reads_fresh_benchmark() {
    struct LocalHost {
        store: PathBuf,
        commands: Vec<(String, Vec<String>)>,
    }
    impl Executor for LocalHost {
        fn run(&mut self, attempt: Attempt) -> Running {
            let task = &attempt.task;
            self.commands
                .push((task.step.clone(), task.command.clone()));
            let folder = PathBuf::from(task.workdir.clone().unwrap_or_default());
            if task.step == "make" {
                std::fs::write(folder.join("out.txt"), "new\n").unwrap();
            } else if task.step == "read" {
                std::fs::write(folder.join("final.txt"), "done\n").unwrap();
            }
            let mut files = Vec::new();
            for output in &task.outputs {
                let path = Path::new(output.trim_end_matches('/'));
                let Ok(metadata) = std::fs::metadata(path) else {
                    continue;
                };
                let location = self.store.join(format!("{}-{}", task.id, files.len()));
                if metadata.is_file() {
                    std::fs::copy(path, &location).unwrap();
                }
                files.push(OutputFile {
                    path: output.clone(),
                    location: location.to_string_lossy().into_owned(),
                    directory: metadata.is_dir(),
                    ..OutputFile::default()
                });
            }
            let started = std::time::SystemTime::UNIX_EPOCH;
            let ended = started + std::time::Duration::from_secs(2);
            Running::ended(Ok(Outcome {
                id: task.id,
                files,
                started: Some(started),
                ended: Some(ended),
                ..Outcome::default()
            }))
        }

        fn files(&self) -> Option<std::sync::Arc<dyn workflow_graph::Files>> {
            Some(std::sync::Arc::new(workflow_graph::LocalFiles))
        }
    }

    let snakefile = r#"
rule all:
    input: "final.txt"
rule make:
    output: "out.txt"
    benchmark: "times.tsv"
    shell: "unused"
rule read:
    input: "out.txt", "times.tsv"
    output: "final.txt"
    params: seen=lambda wildcards, input: open(input[1]).read().splitlines()[-1]
    shell: "echo '{params.seen}'"
"#;
    let folder = folder();
    let work = folder.path().join("work");
    std::fs::write(work.join("Snakefile"), snakefile).unwrap();
    std::fs::write(work.join("out.txt"), "old\n").unwrap();
    std::fs::write(work.join("times.tsv"), "s\told\n99.00\tstale\n").unwrap();
    std::fs::write(work.join("final.txt"), "old\n").unwrap();
    let launch = Launch {
        target: work.clone(),
        scratch: folder.path().join("scratch"),
        forceall: true,
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let store = folder.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let mut host = LocalHost {
        store,
        commands: Vec::new(),
    };
    let execution = Engine::new(&mut host).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let read_cmd = host
        .commands
        .iter()
        .find(|(step, _)| step == "read")
        .map(|(_, cmd)| cmd.join(" "))
        .expect("read ran");
    assert!(!read_cmd.contains("stale"), "{read_cmd}");
    assert!(read_cmd.contains("2.00\t"), "{read_cmd}");
}

/// A benchmark producer and its reader in one shared group must not run in one task, or the
/// reader sees the stale benchmark file of an earlier run before the new one is written.
#[test]
fn reads_grouped_benchmark() {
    struct LocalHost {
        store: PathBuf,
        seen: Vec<String>,
        commands: Vec<(String, Vec<String>)>,
    }
    impl Executor for LocalHost {
        fn run(&mut self, attempt: Attempt) -> Running {
            let task = &attempt.task;
            self.commands
                .push((task.step.clone(), task.command.clone()));
            let folder = PathBuf::from(task.workdir.clone().unwrap_or_default());
            if task
                .outputs
                .iter()
                .any(|output| output.ends_with("out.txt"))
            {
                std::fs::write(folder.join("out.txt"), "new\n").unwrap();
            }
            if task
                .outputs
                .iter()
                .any(|output| output.ends_with("final.txt"))
            {
                let text = std::fs::read_to_string(folder.join("times.tsv")).unwrap_or_default();
                self.seen.push(text);
                std::fs::write(folder.join("final.txt"), "done\n").unwrap();
            }
            let mut files = Vec::new();
            for output in &task.outputs {
                let path = Path::new(output.trim_end_matches('/'));
                let Ok(metadata) = std::fs::metadata(path) else {
                    continue;
                };
                let location = self.store.join(format!("{}-{}", task.id, files.len()));
                if metadata.is_file() {
                    std::fs::copy(path, &location).unwrap();
                }
                files.push(OutputFile {
                    path: output.clone(),
                    location: location.to_string_lossy().into_owned(),
                    directory: metadata.is_dir(),
                    ..OutputFile::default()
                });
            }
            let started = std::time::SystemTime::UNIX_EPOCH;
            let ended = started + std::time::Duration::from_secs(2);
            Running::ended(Ok(Outcome {
                id: task.id,
                files,
                started: Some(started),
                ended: Some(ended),
                ..Outcome::default()
            }))
        }

        fn files(&self) -> Option<std::sync::Arc<dyn workflow_graph::Files>> {
            Some(std::sync::Arc::new(workflow_graph::LocalFiles))
        }
    }

    let snakefile = r#"
rule all:
    input: "final.txt"
rule make:
    output: "out.txt"
    benchmark: "times.tsv"
    group: "g"
    shell: "unused"
rule read:
    input: "out.txt", "times.tsv"
    output: "final.txt"
    group: "g"
    params: seen=lambda wildcards, input: open(input[1]).read().splitlines()[-1]
    shell: "echo '{params.seen}'"
"#;
    let folder = folder();
    let work = folder.path().join("work");
    std::fs::write(work.join("Snakefile"), snakefile).unwrap();
    std::fs::write(work.join("out.txt"), "old\n").unwrap();
    std::fs::write(work.join("times.tsv"), "s\told\n99.00\tstale\n").unwrap();
    std::fs::write(work.join("final.txt"), "old\n").unwrap();
    let launch = Launch {
        target: work.clone(),
        scratch: folder.path().join("scratch"),
        forceall: true,
        ..Launch::default()
    };
    let options = snakemake_runtime::RunSettings {
        shared_workdir: true,
        ..Default::default()
    };
    let mut driver = snakemake_runtime::driver_with_options(&launch, Default::default(), options)
        .expect("a driver");
    let store = folder.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let mut host = LocalHost {
        store,
        seen: Vec::new(),
        commands: Vec::new(),
    };
    let execution = Engine::new(&mut host).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let seen = host.seen.join("\n");
    assert!(!seen.contains("stale"), "reader saw stale file: {seen}");
    assert!(seen.contains("2.00\t"), "reader missed fresh file: {seen}");
    let read_cmd = host
        .commands
        .iter()
        .find(|(step, _)| step == "read")
        .map(|(_, cmd)| cmd.join(" "))
        .expect("read ran as its own task");
    assert!(!read_cmd.contains("stale"), "{read_cmd}");
    assert!(read_cmd.contains("2.00\t"), "{read_cmd}");
}
