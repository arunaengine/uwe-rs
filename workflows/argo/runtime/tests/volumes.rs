//! Checks authorized host paths, explicit backing volumes and container mount conflicts.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;

use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use argo_runtime::library::{Library, load_file};
use argo_runtime::{ArgoDriver, Options, Policy, Services};
use workflow_graph::{Driver, DriverError, Launch, Outcome, OutputFile, Task};

fn start(folder: &Path, source: &str, policy: Policy) -> Result<Vec<Task>, DriverError> {
    let target = folder.join("workflow.yaml");
    std::fs::write(&target, format!("apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {{name: volumes}}\nspec:\n  entrypoint: main\n  volumes:\n  - name: data\n    {source}\n  templates:\n  - name: main\n    container:\n      image: alpine\n      volumeMounts: [{{name: data, mountPath: /data, readOnly: true}}]\n")).unwrap();
    argo_runtime::driver_with(
        &Launch {
            target,
            ..Launch::default()
        },
        Services {
            policy,
            ..Services::default()
        },
    )?
    .start()
}

#[test]
fn confines_host_paths() {
    let folder = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let policy = Policy {
        host_roots: Some(vec![folder.path().to_owned()]),
        ..Policy::default()
    };
    let source = |path: &Path| format!("hostPath: {{path: '{}', type: Directory}}", path.display());
    assert!(start(folder.path(), &source(folder.path()), policy.clone()).is_ok());
    let failure = start(folder.path(), &source(outside.path()), policy.clone()).unwrap_err();
    assert!(failure.unsupported && failure.message.contains("authorized roots"));
    let link = folder.path().join("escape");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    assert!(start(folder.path(), &source(&link), policy).is_err());
    assert!(start(folder.path(), &source(outside.path()), Policy::default()).is_ok());
    assert!(
        start(
            folder.path(),
            &source(folder.path()),
            Policy {
                host_roots: Some(Vec::new()),
                ..Policy::default()
            }
        )
        .is_err()
    );
}

#[test]
fn requires_volume_mappings() {
    let folder = tempfile::tempdir().unwrap();
    let backing = tempfile::tempdir().unwrap();
    std::fs::write(backing.path().join("reference"), "data").unwrap();
    for source in [
        "persistentVolumeClaim: {claimName: reference}",
        "nfs: {server: example, path: /reference}",
    ] {
        let failure = start(folder.path(), source, Policy::default()).unwrap_err();
        assert!(failure.unsupported && failure.message.contains("explicit host volume mapping"));
        let policy = Policy {
            host_roots: Some(Vec::new()),
            volumes: [("data".into(), backing.path().to_owned())].into(),
        };
        let tasks = start(folder.path(), source, policy).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].inputs[0].source,
            backing.path().canonicalize().unwrap().to_string_lossy()
        );
    }
}

#[test]
fn checks_mount_views() {
    let folder = tempfile::tempdir().unwrap();
    for (second, conflict) in [
        ("{name: other, mountPath: /data}", true),
        ("{name: data, mountPath: /data, readOnly: true}", true),
        ("{name: data, mountPath: /data, subPath: different}", true),
        ("{name: data, mountPath: /data, readOnly: false}", false),
        ("{name: other, mountPath: /other}", false),
    ] {
        for set in [false, true] {
            let containers = if set {
                format!(
                    "    containerSet:\n      containers:\n      - name: main\n        image: alpine\n        volumeMounts: [{{name: data, mountPath: /data}}]\n      - name: other\n        image: alpine\n        volumeMounts: [{second}]\n"
                )
            } else {
                format!(
                    "    container:\n      image: alpine\n      volumeMounts: [{{name: data, mountPath: /data}}]\n    sidecars:\n    - name: other\n      image: alpine\n      volumeMounts: [{second}]\n"
                )
            };
            let target = folder.path().join("workflow.yaml");
            std::fs::write(&target, format!("apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {{name: mounts}}\nspec:\n  entrypoint: main\n  volumes: [{{name: data, emptyDir: {{}}}}, {{name: other, emptyDir: {{}}}}]\n  templates:\n  - name: main\n{containers}")).unwrap();
            let mut run = argo_runtime::driver(&Launch {
                target,
                ..Launch::default()
            })
            .unwrap();
            let result = run.start();
            if conflict {
                let failure = result.unwrap_err();
                assert!(
                    failure.unsupported && failure.message.contains("per-container mount views")
                );
            } else {
                assert_eq!(result.unwrap().len(), 1);
            }
        }
    }
}

#[test]
fn retains_created_claims() {
    let folder = tempfile::tempdir().unwrap();
    let target = folder.path().join("workflow.yaml");
    std::fs::write(&target, "apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {name: claim}\nspec:\n  entrypoint: main\n  volumeClaimTemplates:\n  - metadata: {name: backing}\n    spec: {}\n  volumes: [{name: alias, persistentVolumeClaim: {claimName: backing}}]\n  templates:\n  - name: main\n    container:\n      image: alpine\n      volumeMounts: [{name: alias, mountPath: /data}]\n").unwrap();
    let mut run = argo_runtime::driver(&Launch {
        target,
        ..Launch::default()
    })
    .unwrap();
    assert_eq!(run.start().unwrap().len(), 1);
}

/// The folder of a user: a file and a folder with a link to each, and links to nothing and to
/// the folder itself.
const FOLDER: &str = "mkdir v2 empty; echo keep > keep.txt; ln -s keep.txt link.txt; echo x > v2/x; \
                      ln -s v2 current; ln -s gone nowhere; ln -s . self";

fn shell(folder: &Path, script: &str) {
    let mut command = std::process::Command::new("bash");
    let status = command.args(["-ec", script]).current_dir(folder).status();
    assert!(status.unwrap().success(), "{script}");
}

/// Every entry below a folder: a folder as `a/`, a link as `a -> b` and a file as `a = text`.
fn listed(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![folder.to_owned()];
    while let Some(path) = pending.pop() {
        for entry in std::fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap().path();
            let name = entry.strip_prefix(folder).unwrap().display().to_string();
            if entry.is_symlink() {
                let link = std::fs::read_link(&entry).unwrap();
                found.push(format!("{name} -> {}", link.display()));
            } else if entry.is_dir() {
                found.push(format!("{name}/"));
                pending.push(entry);
            } else {
                let text = std::fs::read_to_string(&entry).unwrap();
                found.push(format!("{name} = {}", text.trim_end()));
            }
        }
    }
    found.sort();
    found
}

const DATA: &str = "{name: data, mountPath: /data}";

/// Runs a step for each script, after `&` beside the one before, with the `mounts` of `host` as
/// `data`, of `out` beside it and of a ConfigMap as `map`, and gives the warnings. `during` runs
/// in `host` before the first step ends. As in a real run, a link comes as a file.
fn run_steps(host: &Path, mounts: &str, scripts: &[&str], during: &str) -> Vec<String> {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let (mut steps, mut templates) = (String::new(), String::new());
    for (index, script) in scripts.iter().enumerate() {
        let group = if script.starts_with('&') {
            "      -"
        } else {
            "    - -"
        };
        steps.push_str(&format!("{group} {{name: s{index}, template: t{index}}}\n"));
        templates.push_str(&format!("  - name: t{index}\n    container: {{image: alpine, command: [run], volumeMounts: [{mounts}]}}\n"));
    }
    let target = root.join("workflow.yaml");
    std::fs::write(&target, format!("apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {{name: links}}\nspec:\n  entrypoint: main\n  volumes: [{{name: data, hostPath: {{path: '{}', type: Directory}}}}, {{name: map, configMap: {{name: settings}}}}, {{name: deep, configMap: {{name: settings, items: [{{key: key, path: hold/key}}, {{key: key, path: hold/more}}]}}}}, {{name: out, hostPath: {{path: '{}', type: Directory}}}}]\n  volumeClaimTemplates: [{{metadata: {{name: claim}}}}]\n  templates:\n  - name: main\n    steps:\n{steps}{templates}---\napiVersion: v1\nkind: ConfigMap\nmetadata: {{name: settings}}\ndata: {{key: value}}\n", host.display(), host.with_file_name("out").display())).unwrap();
    let documents = load_file(&target).unwrap();
    let library = Library::new();
    library.add_documents(0, documents.iter().cloned());
    let document = documents[0].clone();
    let options = Options {
        scratch: root.join("scratch"),
        ..Options::default()
    };
    let mut driver = ArgoDriver::new(document, Rc::new(library), options);
    let mut tasks = driver.start().unwrap();
    for (index, script) in scripts.iter().enumerate() {
        let task = tasks.remove(0);
        let (got, back) = (
            root.join(format!("got{index}")),
            root.join(format!("back{index}")),
        );
        std::fs::create_dir_all(got.join("work")).unwrap();
        for input in &task.inputs {
            let place = got.join(input.path.trim_start_matches('/'));
            let (source, target) = (&input.source, place.display());
            let known = [host, &host.with_file_name("out"), root];
            if input.directory
                && !known
                    .iter()
                    .any(|known| Path::new(source).starts_with(known))
            {
                let above = Path::new(source).parent().unwrap().metadata().unwrap();
                let mode = above.permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "nobody else reaches the copy of a volume");
            }
            std::fs::create_dir_all(place.parent().unwrap()).unwrap();
            match &input.content {
                Some(content) => std::fs::write(&place, content).unwrap(),
                None if source.is_empty() => std::fs::create_dir_all(&place).unwrap(),
                None if input.directory => shell(
                    root,
                    &format!(
                        "mkdir -p {target}; cp -R '{source}/.' {target}; cd {target}; chmod -R u+rwX,a+rX .; find . -type l | while read link; do if [ -f $link ]; then cp --remove-destination $(readlink -f $link) $link; fi; done"
                    ),
                ),
                None => shell(root, &format!("cp '{source}' {target}")),
            }
        }
        shell(&got.join("data"), script.trim_start_matches('&'));
        if index == 0 {
            shell(host, during);
        }
        let mut files = Vec::new();
        for (at, path) in task.outputs.iter().enumerate() {
            let place = match path.strip_prefix('/') {
                Some(path) => got.join(path),
                None => got.join("work").join(path),
            };
            let target = back.join(at.to_string());
            shell(
                root,
                &format!(
                    "mkdir -p {0}; cp -RL {1}/. {0} 2> /dev/null || true; chmod -R a+rX {0}",
                    target.display(),
                    place.display()
                ),
            );
            files.push(OutputFile {
                path: path.clone(),
                location: target.to_string_lossy().into_owned(),
                directory: true,
                ..OutputFile::default()
            });
        }
        tasks.extend(
            driver
                .complete(Outcome {
                    id: task.id,
                    files,
                    ..Outcome::default()
                })
                .unwrap(),
        );
    }
    driver
        .finish()
        .unwrap_or_else(|error| panic!("{scripts:?}: {error}"));
    driver.warnings().to_vec()
}

/// A folder of the user changes only where the task changed it, whatever its links lead to.
#[test]
fn keeps_host_links() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("echo n > new", &[], &["new = n"]),
        ("echo n > keep.txt", &["keep.txt = keep"], &["keep.txt = n"]),
        ("echo n > current/x", &["v2/x = x"], &["v2/x = n"]),
        ("echo n > v2/new", &[], &["v2/new = n"]),
        ("rm keep.txt", &["keep.txt = keep"], &[]),
        ("rm v2/x", &["v2/x = x"], &[]),
        (
            "rm link.txt current",
            &["current -> v2", "link.txt -> keep.txt"],
            &[],
        ),
        ("rm -r v2", &["v2/", "v2/x = x"], &[]),
        // What the task put in place of a link comes back as a file or a folder.
        (
            "echo n > link.txt",
            &["link.txt -> keep.txt"],
            &["link.txt = n"],
        ),
        (
            "rm nowhere; echo n > nowhere",
            &["nowhere -> gone"],
            &["nowhere = n"],
        ),
        (
            "mkdir v3; echo 3 > v3/x; ln -sfn v3 current",
            &["current -> v2"],
            &["current/", "current/x = 3", "v3/", "v3/x = 3"],
        ),
    ];
    let mut wrong = Vec::new();
    for (script, gone, made) in cases {
        for (mount, below) in [
            (DATA, ""),
            ("{name: data, subPath: sub, mountPath: /data}", "sub"),
        ] {
            let host = tempfile::tempdir().unwrap();
            let folder = host.path().join(below);
            std::fs::create_dir_all(&folder).unwrap();
            shell(&folder, FOLDER);
            let mut expected = listed(&folder);
            expected.retain(|entry| !gone.contains(&entry.as_str()));
            expected.extend(made.iter().map(|entry| (*entry).to_owned()));
            expected.sort();
            let ran = std::panic::catch_unwind(|| run_steps(host.path(), mount, &[script], ":"));
            let found = listed(&folder);
            if ran.is_err() || found != expected {
                wrong.push(format!(
                    "{script} ({mount}) ran: {}\n  {found:?}\n  {expected:?}",
                    ran.is_ok()
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The next step sees what the last one made of a link, and writes there and not behind it.
#[test]
fn moves_folder_links() {
    let host = tempfile::tempdir().unwrap();
    shell(host.path(), FOLDER);
    let first = "mkdir v3; echo 3 > v3/x; chmod 444 v3/x; ln -sfn v3 current";
    let second = "cat current/x > seen; echo n > current/new";
    let warnings = run_steps(host.path(), DATA, &[first, second], ":");
    let found = listed(host.path());
    for entry in ["seen = 3", "current/new = n", "v2/x = x"] {
        assert!(
            found.iter().any(|known| known == entry),
            "{entry}: {found:?}"
        );
    }
    assert!(!host.path().join("v2/new").exists(), "{found:?}");
    // A store keeps its files read-only, those of the user stay writable.
    let copied = std::fs::metadata(host.path().join("current/x")).unwrap();
    assert_eq!(copied.permissions().mode() & 0o200, 0o200);
    let said = |text: &str| warnings.iter().any(|warning| warning.contains(text));
    assert!(said("current") && said("nowhere"), "{warnings:?}");
}

/// A changed file keeps the mode that the user gave it.
#[test]
fn keeps_file_modes() {
    let host = tempfile::tempdir().unwrap();
    shell(
        host.path(),
        "for mode in 600 640 755 744 444; do echo a > $mode; chmod $mode $mode; done",
    );
    run_steps(
        host.path(),
        DATA,
        &[
            "for mode in 600 640 755 744 444; do echo b > new; chmod --reference=$mode new; mv -f new $mode; done",
        ],
        ":",
    );
    for mode in ["600", "640", "755", "744", "444"] {
        let file = host.path().join(mode);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "b\n", "{mode}");
        let found = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(format!("{found:o}"), mode);
    }
}

/// A file that someone else writes to while the task runs keeps what they wrote.
#[test]
fn keeps_other_writers() {
    let host = tempfile::tempdir().unwrap();
    shell(
        host.path(),
        "for name in log file busy gone; do echo a > $name; done",
    );
    let during = "echo b >> log; echo b >> busy; echo theirs > other; rm file";
    let script = "echo n > new; echo mine > other; rm busy gone";
    let warnings = run_steps(host.path(), DATA, &[script], during);
    let expected = ["busy = a\nb", "log = a\nb", "new = n", "other = theirs"];
    assert_eq!(listed(host.path()), expected);
    let said = |name: &str| warnings.iter().any(|warning| warning.contains(name));
    assert!(
        said("busy changed") && said("other changed"),
        "{warnings:?}"
    );
}

/// A file in the place of a folder does not take the files of the folder with it.
#[test]
fn keeps_replaced_folders() {
    let host = tempfile::tempdir().unwrap();
    shell(
        host.path(),
        "mkdir -p d/e; echo a > d/a; echo b > d/e/b; echo c > c",
    );
    let script = "rm -r d; echo f > d; rm c; echo n > new";
    let warnings = run_steps(host.path(), DATA, &[script], ":");
    let expected = ["d/", "d/a = a", "d/e/", "d/e/b = b", "new = n"];
    assert_eq!(listed(host.path()), expected);
    assert!(
        warnings.iter().any(|warning| warning.contains("folder d")),
        "{warnings:?}"
    );
}

/// What another mount lays over a folder is not the folder of the user, also behind a link.
#[test]
fn leaves_nested_mounts() {
    for (place, setup) in [("config", ":"), ("current/config", "ln -s . current")] {
        let host = tempfile::tempdir().unwrap();
        shell(
            host.path(),
            &format!("{setup}; mkdir config; echo mine > config/mine; echo mine > config/key"),
        );
        let nested = format!("{DATA}, {{name: map, mountPath: /data/{place}}}");
        let script = "rm -f config/mine; echo n > new; echo n > config/made; echo n > config-new";
        run_steps(host.path(), &nested, &[script], ":");
        let mut found = listed(host.path());
        found.retain(|entry| !entry.starts_with("current"));
        let expected = [
            "config-new = n",
            "config/",
            "config/key = mine",
            "config/mine = mine",
            "new = n",
        ];
        assert_eq!(found, expected, "{place}");
    }
}

/// The files of a volume that another mount covers do not get into the folder of that mount,
/// whatever the volume is and in both orders.
#[test]
fn separates_nested_folders() {
    let fill = "mkdir -p ../claim/hold; echo mine | tee ../claim/hold/key ../claim/hold/more";
    let read_only = DATA.replace("/data", "/data, readOnly: true");
    let claim = "{name: claim, mountPath: /claim}, {name: claim, mountPath: /data, readOnly: true}";
    let config = "{name: deep, mountPath: /data}";
    for outer in [DATA, &read_only, claim, config] {
        let inner = "{name: out, mountPath: /data/hold}";
        for mounts in [format!("{outer}, {inner}"), format!("{inner}, {outer}")] {
            let folder = tempfile::tempdir().unwrap();
            shell(
                folder.path(),
                "mkdir -p in/hold out; echo mine | tee in/hold/key in/hold/more; echo theirs > out/key",
            );
            let host = folder.path().join("in");
            run_steps(&host, &mounts, &[fill, "echo n > hold/new"], ":");
            let expected = [
                "in/",
                "in/hold/",
                "in/hold/key = mine",
                "in/hold/more = mine",
                "out/",
                "out/key = theirs",
                "out/new = n",
            ];
            assert_eq!(listed(folder.path()), expected, "{mounts}");
        }
    }
}

/// A mount in the place of a link leaves the folder that the link led to for the task.
#[test]
fn keeps_link_targets() {
    let host = tempfile::tempdir().unwrap();
    shell(host.path(), "mkdir v2; echo x > v2/x; ln -s v2 current");
    let mounts = format!("{DATA}, {{name: map, mountPath: /data/current}}");
    let script = "echo n > v2/x; echo n > v2/new; echo n > current/lost";
    run_steps(host.path(), &mounts, &[script], ":");
    let expected = ["current -> v2", "v2/", "v2/new = n", "v2/x = n"];
    assert_eq!(listed(host.path()), expected);
}

/// A relative output is not the mount of the same name.
#[test]
fn separates_relative_outputs() {
    let host = tempfile::tempdir().unwrap();
    shell(host.path(), "echo a > a; echo b > b");
    let mounts = format!("{DATA}]}}\n    outputs: {{artifacts: [{{name: made, path: data}}");
    let script = "mkdir ../work/data; echo r > ../work/data/r; echo n > new";
    run_steps(host.path(), &mounts, &[script], ":");
    assert_eq!(listed(host.path()), ["a = a", "b = b", "new = n"]);
}

/// An output parameter at an absolute path does not read the relative file of the same name.
#[test]
fn separates_parameter_paths() {
    let folder = tempfile::tempdir().unwrap();
    let target = folder.path().join("workflow.yaml");
    let both: &[&str] = &["p", "/p"];
    for (near, made, expected) in [("p", both, "near far"), ("./p", &both[..1], "near none")] {
        std::fs::write(&target, format!("apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {{name: paths}}\nspec:\n  entrypoint: main\n  templates:\n  - name: main\n    steps:\n    - - {{name: a, template: a}}\n    - - name: b\n        template: b\n        arguments: {{parameters: [{{name: p, value: 'near {{{{steps.a.outputs.parameters.far}}}}'}}]}}\n  - name: a\n    container: {{image: alpine, command: [run]}}\n    outputs: {{parameters: [{{name: near, valueFrom: {{path: {near}, default: none}}}}, {{name: far, valueFrom: {{path: /p, default: none}}}}]}}\n  - name: b\n    inputs: {{parameters: [{{name: p}}]}}\n    container: {{image: alpine, command: [echo, '{{{{inputs.parameters.p}}}}']}}\n")).unwrap();
        let documents = load_file(&target).unwrap();
        let options = Options {
            scratch: folder.path().join("scratch"),
            ..Options::default()
        };
        let mut driver = ArgoDriver::new(documents[0].clone(), Rc::new(Library::new()), options);
        let task = driver.start().unwrap().remove(0);
        let files = made.iter().map(|path| {
            let text = ["near", "far"][usize::from(path.starts_with('/'))];
            let location = folder.path().join(text);
            std::fs::write(&location, text).unwrap();
            OutputFile {
                path: (*path).to_owned(),
                location: location.to_string_lossy().into_owned(),
                ..OutputFile::default()
            }
        });
        let outcome = Outcome {
            id: task.id,
            files: files.collect(),
            ..Outcome::default()
        };
        let next = driver.complete(outcome).unwrap();
        assert_eq!(next[0].command, ["echo", expected]);
    }
}

/// Nobody else can read a private file while its changed copy goes back beside it.
#[test]
fn hides_private_copies() {
    let host = tempfile::tempdir().unwrap();
    shell(
        host.path(),
        "head -c 48000000 /dev/zero > secret; chmod 600 secret",
    );
    let stop = std::sync::atomic::AtomicBool::new(false);
    let seen = std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let mut open = std::collections::BTreeSet::new();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for entry in std::fs::read_dir(host.path()).unwrap().flatten() {
                    let mode = entry
                        .metadata()
                        .map_or(0, |known| known.permissions().mode());
                    if mode & 0o077 != 0 {
                        open.insert(format!("{:?} {:o}", entry.file_name(), mode & 0o777));
                    }
                }
            }
            open
        });
        let ran = std::panic::catch_unwind(|| {
            run_steps(host.path(), DATA, &["echo more >> secret"], ":");
        });
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let seen = watcher.join().unwrap();
        ran.unwrap();
        seen
    });
    assert!(seen.is_empty(), "{seen:?}");
}

/// A new file with the content of a private one, like a renamed one, is private too, also in
/// later steps; of several such files the strictest mode counts.
#[test]
fn keeps_renamed_private() {
    let host = tempfile::tempdir().unwrap();
    shell(
        host.path(),
        "chmod 755 .; echo s > secret; cp secret twin; echo p > public; : > empty; chmod 600 secret empty; chmod 640 twin",
    );
    let first =
        "mv secret renamed; cp twin copy; cp twin tool; chmod +x tool; cp public other; : > none";
    run_steps(host.path(), DATA, &[first, "mv renamed again"], ":");
    let expected = [
        ("again", 0o600),
        ("copy", 0o600),
        ("tool", 0o700),
        ("twin", 0o640),
        ("other", 0o644),
        ("none", 0o644),
    ];
    for (name, mode) in expected {
        let found = std::fs::metadata(host.path().join(name)).unwrap();
        assert_eq!(found.permissions().mode() & 0o777, mode, "{name}");
    }
}

/// The content of a private file stays private on every way to another name.
#[test]
fn keeps_content_private() {
    let both = format!("{DATA}, {{name: out, mountPath: /out}}");
    let through = format!("{both}, {{name: claim, mountPath: /claim}}");
    let reading = both.replace("/data", "/data, readOnly: true");
    let below = both.replace("/data", "/data, subPath: closed");
    let deeper = both.replace("/data", "/data, subPath: closed/deep");
    let twice = format!("{DATA}, {{name: data, mountPath: /second, readOnly: true}}");
    let cases: &[(&str, &[&str], &str, u32)] = &[
        (DATA, &["mv -f secret public"], "in/public", 0o600),
        (DATA, &["ln -sfn hold current"], "in/current/key", 0o600),
        (DATA, &["mv closed open"], "in/open/deep/a", 0o600),
        (DATA, &["cp shared copy"], "in/copy", 0o640),
        (DATA, &["ln -s secret alias"], "in/alias", 0o600),
        (
            DATA,
            &["echo more >> secret", "&mv secret moved"],
            "in/moved",
            0o600,
        ),
        (&both, &["cp secret ../out/s"], "out/s", 0o600),
        (&reading, &["cp -r closed ../out/c"], "out/c/deep/a", 0o600),
        (&below, &["cp deep/a ../out/a"], "out/a", 0o600),
        (&deeper, &["cp a ../out/a"], "out/a", 0o600),
        (
            &through,
            &["mv secret ../claim/s", "cp ../claim/s ../out/s"],
            "out/s",
            0o600,
        ),
        (&both, &["cp public ../out/p"], "out/p", 0o644),
        (
            &twice,
            &["echo more >> secret", "&mv secret moved"],
            "in/moved",
            0o600,
        ),
    ];
    let mut wrong = Vec::new();
    for (mounts, scripts, file, mode) in cases {
        let folder = tempfile::tempdir().unwrap();
        let host = folder.path().join("in");
        shell(
            folder.path(),
            "mkdir -p out in/hold in/closed/deep in/v2; cd in; ln -s v2 current; echo s > secret; echo k > hold/key; echo c > closed/deep/a; echo g > shared; echo p > public; chmod 600 secret hold/key; chmod 640 shared; chmod 700 closed",
        );
        run_steps(&host, mounts, scripts, ":");
        let found = std::fs::metadata(folder.path().join(file)).unwrap();
        let found = found.permissions().mode() & 0o777;
        if found != *mode {
            wrong.push(format!("{scripts:?}: {found:o} instead of {mode:o}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A folder that is private itself, mounted as a whole.
    let folder = tempfile::tempdir().unwrap();
    let setup = "mkdir -m 700 in; mkdir -m 755 out; echo c > in/a; chmod 644 in/a";
    shell(folder.path(), setup);
    run_steps(&folder.path().join("in"), &both, &["cp a ../out/a"], ":");
    let found = std::fs::metadata(folder.path().join("out/a")).unwrap();
    assert_eq!(found.permissions().mode() & 0o777, 0o600);
    // The user changes the private file while a task that only reads the folder copies it.
    let folder = tempfile::tempdir().unwrap();
    shell(folder.path(), "mkdir in out; echo a > in/s; chmod 600 in/s");
    let during = "echo b > s";
    run_steps(
        &folder.path().join("in"),
        &reading,
        &["cp s ../out/s"],
        during,
    );
    let found = std::fs::metadata(folder.path().join("out/s")).unwrap();
    assert_eq!(found.permissions().mode() & 0o777, 0o600);
}

/// Of two tasks that change or remove one file at the same time the last one wins, and uwe
/// says so.
#[test]
fn names_lost_changes() {
    let host = tempfile::tempdir().unwrap();
    shell(
        host.path(),
        "for name in log calm cut moved both; do echo old > $name; done",
    );
    let scripts = [
        "echo a >> log; echo a > new; echo same > calm; echo a >> cut; rm moved both",
        "&echo b >> log; echo b > new; echo same > calm; rm cut both; echo b >> moved",
        "echo c >> log; rm calm",
    ];
    let warnings = run_steps(host.path(), DATA, &scripts, ":");
    let expected = ["log = old\nb\nc", "moved = old\nb", "new = b"];
    assert_eq!(listed(host.path()), expected);
    let mut named: Vec<&str> = (warnings.iter())
        .filter_map(|warning| warning.split_once(" changed or removed twice"))
        .filter_map(|(start, _)| start.split(' ').rev().nth(1))
        .collect();
    named.sort();
    assert_eq!(named, ["cut", "log", "moved", "new"], "{warnings:?}");
}
