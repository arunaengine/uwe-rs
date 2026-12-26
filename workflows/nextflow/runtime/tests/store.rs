//! Checks persistent process output reuse and completion delivery.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use nextflow_evaluator::interpreter::Host;
use nextflow_evaluator::lower::lower_module;
use nextflow_evaluator::value::PathValue;
use nextflow_parser::parse_script;
use nextflow_runtime::{Options, Run, TaskOutcome};
use std::rc::Rc;

#[derive(Default)]
struct Output(String);
impl Host for Output {
    fn print(&mut self, text: &str) {
        self.0.push_str(text);
    }
}

#[test]
fn reuses_stored_outputs() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    std::fs::create_dir(&store).unwrap();
    std::fs::write(store.join("out.txt"), "stored").unwrap();
    let source = format!(
        "process P {{\n storeDir '{}'\n output:\n path 'out.txt'\n path 'optional.txt', optional: true\n script:\n 'exit 9'\n}}\nworkflow {{ P(); P.out[0].view {{ it.text }} }}",
        store.display()
    );
    let parsed = parse_script(&source);
    let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
    let mut output = Output::default();
    let (mut run, requests) = Run::start(&module, &Options::default(), &mut output).unwrap();
    assert!(requests.is_empty());
    run.finish(&mut output).unwrap();
    assert_eq!(output.0, "stored\n");
}

#[test]
fn stores_completed_outputs() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    std::fs::create_dir(&store).unwrap();
    std::fs::write(store.join("optional.txt"), "optional").unwrap();
    std::os::unix::fs::symlink(root.path().join("gone"), store.join("out.txt")).unwrap();
    let source = format!(
        "process P {{\n storeDir '{}'\n output:\n path 'out.txt'\n path 'optional.txt', optional: true\n script:\n 'true'\n}}\nworkflow {{ P(); P.out[0].view {{ it.text }} }}",
        store.display()
    );
    let parsed = parse_script(&source);
    let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
    let mut output = Output::default();
    let (mut run, mut requests) = Run::start(&module, &Options::default(), &mut output).unwrap();
    assert_eq!(requests.len(), 1);
    let request = requests.pop().unwrap();
    let original = root.path().join("original");
    std::fs::write(&original, "computed").unwrap();
    let requests = run
        .complete(
            TaskOutcome {
                id: request.id,
                files: vec![(
                    "out.txt".into(),
                    PathValue::parse(&original.to_string_lossy(), "/"),
                )],
                ..TaskOutcome::default()
            },
            &mut output,
        )
        .unwrap();
    assert!(requests.is_empty());
    run.finish(&mut output).unwrap();
    assert_eq!(
        std::fs::read_to_string(store.join("out.txt")).unwrap(),
        "computed"
    );
    assert!(original.exists());
    assert_eq!(output.0, "computed\n");
}

#[test]
fn stores_visible_outputs() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    let source = format!(
        "process P {{\n storeDir '{}'\n output:\n path '*'\n script:\n 'true'\n}}\nworkflow {{ P(); P.out.view {{ it.text }} }}",
        store.display()
    );
    let parsed = parse_script(&source);
    let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
    let mut output = Output::default();
    let (mut run, requests) = Run::start(&module, &Options::default(), &mut output).unwrap();
    let files = [".command.sh", "out.txt"].map(|name| {
        let original = root.path().join(name);
        std::fs::write(&original, name).unwrap();
        let path = PathValue::parse(&original.to_string_lossy(), "/");
        (name.to_owned(), path)
    });
    run.complete(
        TaskOutcome {
            id: requests[0].id,
            files: files.to_vec(),
            ..TaskOutcome::default()
        },
        &mut output,
    )
    .unwrap();
    run.finish(&mut output).unwrap();
    assert_eq!(output.0, "out.txt\n");
    let stored = std::fs::read_dir(&store).unwrap();
    let names: Vec<_> = stored.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, ["out.txt"]);
}

/// Ends the task of a process that takes `in.txt` with these files, a name with `/` at its end
/// being a folder, and gives what the run printed.
fn ended(root: &std::path::Path, body: &str, made: &[&str], simulated: bool) -> String {
    let input = root.join("in.txt");
    std::fs::write(&input, "input").unwrap();
    let source = format!(
        "process P {{\n {body}\n script:\n 'make'\n}}\nworkflow {{ P(file('{}')); P.out[0].view {{ \"${{it.name}}\" }} }}",
        input.display()
    );
    let parsed = parse_script(&source);
    let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
    let options = Options {
        simulated,
        ..Options::default()
    };
    let mut output = Output::default();
    let (mut run, requests) = Run::start(&module, &options, &mut output).unwrap();
    let mut outcome = TaskOutcome::default();
    std::fs::create_dir_all(root.join("work")).unwrap();
    for name in made {
        let path = root.join("work").join(name);
        match name.strip_suffix('/') {
            Some(folder) => {
                std::fs::create_dir_all(&path).unwrap();
                outcome.folders.push(folder.to_owned());
            }
            None => std::fs::write(&path, "new").unwrap(),
        }
        let name = name.trim_end_matches('/').to_owned();
        let path = PathValue::parse(path.to_string_lossy().trim_end_matches('/'), "/");
        outcome.files.push((name, path));
    }
    for request in requests {
        outcome.id = request.id;
        run.complete(std::mem::take(&mut outcome), &mut output)
            .unwrap();
    }
    run.finish(&mut output).unwrap();
    output.0
}

#[test]
fn keeps_stored_neighbours() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    std::fs::create_dir_all(store.join("out")).unwrap();
    std::fs::write(store.join("out/.notes"), "mine").unwrap();
    let body = format!(
        "storeDir '{}'\n input:\n path text\n output:\n path '**'",
        store.display()
    );
    let made = ["out/", "out/x.txt", "in.txt"];
    assert_eq!(ended(root.path(), &body, &made, false), "x.txt\n");
    let notes = std::fs::read_to_string(store.join("out/.notes"));
    assert_eq!(notes.expect("the file of the user stays"), "mine");
    assert_eq!(
        std::fs::read_to_string(store.join("out/x.txt")).unwrap(),
        "new"
    );
    assert!(!store.join("in.txt").exists(), "an input is no output");
}

/// A name that links to a shared file gets a file of its own.
#[test]
fn keeps_linked_files() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    let shared = root.path().join("shared.txt");
    std::fs::create_dir(&store).unwrap();
    std::fs::write(&shared, "shared").unwrap();
    std::os::unix::fs::symlink(&shared, store.join("index.txt")).unwrap();
    let body = format!(
        "storeDir '{}'\n input:\n path text\n output:\n path 'index.txt'\n path 'data.txt'",
        store.display()
    );
    let made = ["index.txt", "data.txt"];
    assert_eq!(ended(root.path(), &body, &made, false), "index.txt\n");
    assert_eq!(std::fs::read_to_string(&shared).unwrap(), "shared");
    for name in made {
        let stored = std::fs::read_to_string(store.join(name)).unwrap();
        assert_eq!(stored, "new", "{name}");
    }
}

/// A task that misses an output saves none, as the next run would take them with the older
/// files of the store.
#[test]
fn saves_complete_tasks() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    std::fs::create_dir(&store).unwrap();
    std::fs::write(store.join("index.txt"), "old").unwrap();
    let source = format!(
        "process P {{\n storeDir '{}'\n output:\n path 'data.txt'\n path 'index.txt'\n script:\n 'true'\n}}\nworkflow {{ P() }}",
        store.display()
    );
    let parsed = parse_script(&source);
    let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
    let mut output = Output::default();
    let (mut run, requests) = Run::start(&module, &Options::default(), &mut output).unwrap();
    let made = root.path().join("data.txt");
    std::fs::write(&made, "new").unwrap();
    let outcome = TaskOutcome {
        id: requests[0].id,
        files: vec![(
            "data.txt".into(),
            PathValue::parse(&made.to_string_lossy(), "/"),
        )],
        ..TaskOutcome::default()
    };
    let error = run.complete(outcome, &mut output).unwrap_err().to_string();
    assert!(
        error.contains("Missing output file(s) `index.txt`"),
        "{error}"
    );
    let (_, requests) = Run::start(&module, &Options::default(), &mut output).unwrap();
    assert_eq!(requests.len(), 1, "the next run makes both files");
    assert!(!store.join("data.txt").exists());
}

#[test]
fn knows_stored_folders() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    std::fs::create_dir_all(store.join("out")).unwrap();
    std::fs::write(store.join("out/x.txt"), "stored").unwrap();
    for (pattern, expected) in [("'**'", "x.txt\n"), ("'*', type: 'dir'", "out\n")] {
        let body = format!(
            "storeDir '{}'\n input:\n path text\n output:\n path {pattern}\n path 'out'\n path 'out/x.txt'",
            store.display()
        );
        // No task runs, so one that ends without files would fail.
        assert_eq!(ended(root.path(), &body, &[], false), expected, "{pattern}");
    }
}

#[test]
fn reuses_named_hidden() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    // A copy that another run has not finished, and a folder that nobody may read.
    let private = store.join(".private");
    for folder in [&store, &store.join(".storing-1"), &private] {
        std::fs::create_dir(folder).unwrap();
    }
    for name in [".b.txt", ".c.txt", "a.txt", ".storing-1/a.txt"] {
        std::fs::write(store.join(name), "stored").unwrap();
    }
    let reused = |pattern: &str| {
        let body = format!(
            "storeDir '{}'\n input:\n path text\n output:\n path {pattern}",
            store.display()
        );
        // No task runs, so one that ends without files would fail.
        ended(root.path(), &body, &[], false)
    };
    let mode = std::os::unix::fs::PermissionsExt::from_mode;
    std::fs::set_permissions(&private, mode(0o000)).unwrap();
    assert_eq!(reused("'**.txt'"), "a.txt\n");
    std::fs::set_permissions(&private, mode(0o700)).unwrap();
    for (pattern, expected) in [
        ("'{.b.txt,*.txt}'", "[.b.txt, a.txt]\n"),
        ("'{[.]b.txt,*.txt}'", "[.b.txt, a.txt]\n"),
        ("'*.txt', hidden: true", "[.b.txt, .c.txt, a.txt]\n"),
        ("'**.txt', hidden: true", "[.b.txt, .c.txt, a.txt]\n"),
    ] {
        assert_eq!(reused(pattern), expected, "{pattern}");
    }
}

/// The store gives the hidden files back that a pattern with a dot in brackets took.
#[test]
fn reuses_bracket_dots() {
    for pattern in [
        "'[_.]meta.txt'",
        "'{[_.]meta,x}.txt'",
        "'[+-9_]meta.txt'",
        "'*/[_.]meta.txt'",
    ] {
        let root = tempfile::tempdir().unwrap();
        let body = format!(
            "storeDir '{}'\n input:\n path text\n output:\n path {pattern}",
            root.path().join("stored").display()
        );
        let made = match pattern.contains("*/") {
            true => &["out/", "out/.meta.txt", "out/_meta.txt"][..],
            false => &[".meta.txt", "_meta.txt"],
        };
        let expected = "[.meta.txt, _meta.txt]\n";
        assert_eq!(ended(root.path(), &body, made, false), expected);
        // No task runs now, so one that ends without files would fail.
        let reused = ended(root.path(), &body, &[], false);
        assert_eq!(reused, expected, "{pattern}");
    }
}

/// The simulator may give only an input or another kind than a pattern takes. The run then goes
/// on with the input, or with the other kind when there is nothing else.
#[test]
fn simulates_output_kinds() {
    let root = tempfile::tempdir().unwrap();
    for (pattern, made, expected) in [
        ("'**'", &["out/", "in.txt"][..], "in.txt\n"),
        ("'**'", &["out/"], "out\n"),
        ("'s*', type: 'dir'", &["simulated"], "simulated\n"),
    ] {
        let body = format!("input:\n path text\n output:\n path {pattern}");
        assert_eq!(
            ended(root.path(), &body, made, true),
            expected,
            "{pattern} {made:?}"
        );
    }
}

#[test]
fn simulation_keeps_store() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    let source = format!(
        "process P {{\n storeDir '{}'\n output:\n path 'out.txt'\n script:\n 'true'\n}}\nworkflow {{ P(); P.out.view {{ it.text }} }}",
        store.display()
    );
    let parsed = parse_script(&source);
    let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
    let options = Options {
        simulated: true,
        ..Options::default()
    };
    let mut output = Output::default();
    let (mut run, requests) = Run::start(&module, &options, &mut output).unwrap();
    let original = root.path().join("simulated.txt");
    std::fs::write(&original, "simulated").unwrap();
    run.complete(
        TaskOutcome {
            id: requests[0].id,
            files: vec![(
                "out.txt".into(),
                PathValue::parse(&original.to_string_lossy(), "/"),
            )],
            ..TaskOutcome::default()
        },
        &mut output,
    )
    .unwrap();
    run.finish(&mut output).unwrap();
    assert_eq!(output.0, "simulated\n");
    assert!(
        !store.exists(),
        "simulation must leave persistent storage alone"
    );
    let (_, requests) = Run::start(&module, &Options::default(), &mut output).unwrap();
    assert_eq!(
        requests.len(),
        1,
        "a real run must still compute the output"
    );
}

#[test]
fn optional_outputs_skip() {
    let root = tempfile::tempdir().unwrap();
    let source = format!(
        "process P {{\n storeDir '{}'\n output:\n path '*.txt', optional: true\n script:\n 'exit 9'\n}}\nworkflow {{ P() }}",
        root.path().display()
    );
    let parsed = parse_script(&source);
    let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
    let (_, requests) = Run::start(&module, &Options::default(), &mut Output::default()).unwrap();
    assert!(requests.is_empty());
}

#[test]
fn refuses_store_after() {
    let source = "process P {\n storeDir 'stored'\n afterScript 'true'\n output:\n path 'out.txt'\n script:\n 'true'\n}\nworkflow { P() }";
    let parsed = parse_script(source);
    let module = Rc::new(lower_module(&parsed.tree, source).unwrap());
    let error = Run::start(&module, &Options::default(), &mut Output::default())
        .err()
        .expect("unsupported store ordering");
    assert!(
        error
            .to_string()
            .contains("output transfer before the hook")
    );
}

#[test]
fn ignores_staged_input() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    std::fs::create_dir(&store).unwrap();
    let input = root.path().join("input.txt");
    std::fs::write(&input, "in").unwrap();
    // Only a file matching the staged input name sits in storeDir.
    std::fs::write(store.join("input.txt"), "in").unwrap();
    let source = format!(
        "process P {{\n storeDir '{}'\n input:\n path 'input.txt'\n output:\n path '*'\n script:\n 'echo out > out.txt'\n}}\nworkflow {{ P(file('{}')) }}",
        store.display(),
        input.display()
    );
    let parsed = parse_script(&source);
    let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
    let mut output = Output::default();
    let (_run, requests) = Run::start(&module, &Options::default(), &mut output)
        .expect("does not fail with missing outputs");
    assert_eq!(
        requests.len(),
        1,
        "task must run when storeDir only holds the input name"
    );
}

/// The output options `glob` and `maxDepth` hold for the files of the store too.
#[test]
fn follows_output_options() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    std::fs::create_dir_all(store.join("a/b")).unwrap();
    for name in ["x[1].txt", "x1.txt", "a/one.txt", "a/b/two.txt"] {
        std::fs::write(store.join(name), "stored").unwrap();
    }
    for (pattern, expected) in [
        ("'x[1].txt', glob: false", "x[1].txt\n"),
        ("'x[1].txt'", "x1.txt\n"),
        ("'a/**.txt', maxDepth: 1", "one.txt\n"),
        ("'a/**.txt'", "[two.txt, one.txt]\n"),
    ] {
        let body = format!(
            "storeDir '{}'\n input:\n path text\n output:\n path {pattern}",
            store.display()
        );
        // No task runs, so one that ends without files would fail.
        assert_eq!(ended(root.path(), &body, &[], false), expected, "{pattern}");
    }
    // The first run asks for the file of that name and puts it into the store.
    let other = root.path().join("empty");
    let body = format!(
        "storeDir '{}'\n input:\n path text\n output:\n path 'x[1].txt', glob: false",
        other.display()
    );
    let made = ["x[1].txt", "x1.txt"];
    assert_eq!(ended(root.path(), &body, &made, false), "x[1].txt\n");
    assert!(other.join("x[1].txt").exists() && !other.join("x1.txt").exists());
}

/// A result reused from `storeDir` counts as cached, so `publishDir` does not overwrite an
/// existing published file unless `overwrite: true` is set.
#[test]
fn keeps_published_stored() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("stored");
    let published = root.path().join("published");
    std::fs::create_dir(&store).unwrap();
    std::fs::write(store.join("out.txt"), "stored").unwrap();
    for (option, expected) in [("", false), (", overwrite: true", true)] {
        let source = format!(
            "process P {{\n storeDir '{}'\n publishDir '{}' {option}\n output:\n path 'out.txt'\n script:\n 'exit 9'\n}}\nworkflow {{ P() }}",
            store.display(),
            published.display()
        );
        let parsed = parse_script(&source);
        let module = Rc::new(lower_module(&parsed.tree, &source).unwrap());
        let mut output = Output::default();
        let (mut run, requests) = Run::start(&module, &Options::default(), &mut output).unwrap();
        assert!(requests.is_empty());
        let deliveries = run.take_deliveries();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].overwrite, expected, "option: {option:?}");
        run.finish(&mut output).unwrap();
    }
}
