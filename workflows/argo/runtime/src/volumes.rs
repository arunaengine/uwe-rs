//! Shares files between task volume mounts and writes host paths back.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::cell::{LazyCell, OnceCell};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use argo_parser::model::Template;
use argo_parser::{Node, Value as Yaml};
use workflow_graph::simulator::digest;
use workflow_graph::{Input, OutputFile, Task};

use crate::archives::resolved;
use crate::objects::{KeyRef, config_map};
use crate::pod::output_at;
use crate::run::{Failure, Result, Run, scalar_text};
use crate::tags::{Variables, replace_node};

/// A mount whose files go into its volume when the task in `slot` of its node ends.
#[derive(Clone, Debug)]
pub(crate) struct Written {
    pub slot: usize,
    pub key: String,
    pub path: String,
    pub sub_path: String,
    /// The paths in the volume of the files the task got below the mount.
    pub given: Vec<String>,
    /// The folder the task got in a real run, which shows what it changed at its end.
    pub start: Option<PathBuf>,
    /// The places below the mount that another mount of the container lies over.
    pub hidden: Vec<PathBuf>,
}

/// Where the files of a mounted volume come from.
enum Source {
    /// Files that tasks write, shared under a key; a host path adds the files on the host.
    Shared { key: String, host: Option<Host> },
    ConfigMap {
        reference: KeyRef,
        items: Vec<(String, String)>,
    },
    Secret {
        reference: KeyRef,
        items: Vec<(String, String)>,
    },
}

/// A path of the machine that runs uwe, read as a `hostPath` volume.
struct Host {
    path: String,
    file: bool,
    create: bool,
}

/// `items` of a ConfigMap or Secret volume: keys and the paths of their files.
fn items(source: &Node) -> Vec<(String, String)> {
    match source.get("items").map(|items| &items.value) {
        Some(Yaml::Sequence(items)) => items
            .iter()
            .map(|item| {
                let text = |key: &str| item.get(key).map(scalar_text).unwrap_or_default();
                (text("key"), text("path"))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A mount path without `.` parts, which an empty parameter can leave, like `/mnt/input/.`.
fn clean(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|part| *part != ".").collect();
    parts.join("/")
}

/// A path below a mount path.
fn below(mount: &str, relative: &str) -> String {
    format!("{}/{relative}", mount.trim_end_matches('/'))
}

impl Run {
    /// The volume of this name: of the template, of the workflow, or a claim template.
    fn volume(&mut self, index: usize, template: &Template, name: &str) -> Result<Option<Source>> {
        if let Some(path) = self.options.policy.volumes.get(name) {
            let path = path
                .canonicalize()
                .map_err(|error| Failure::error(format!("volume {name}: {error}")))?;
            return Ok(Some(Source::Shared {
                key: format!("host:{}", path.display()),
                host: Some(Host {
                    file: path.is_file(),
                    path: path.to_string_lossy().into_owned(),
                    create: false,
                }),
            }));
        }
        let named = |volumes: &[Node]| {
            volumes
                .iter()
                .find(|volume| volume.get("name").and_then(Node::as_str) == Some(name))
                .cloned()
        };
        let volume = match named(&template.volumes) {
            Some(volume) => volume,
            None => match named(&self.spec.volumes) {
                Some(mut volume) => {
                    let variables = Variables::new(self.globals.clone());
                    let _ = replace_node(&mut volume, &variables, true);
                    volume
                }
                None => {
                    let claims = &self.spec.volume_claim_templates;
                    let claimed = claims.iter().any(|claim| {
                        claim
                            .get("metadata")
                            .and_then(|metadata| metadata.get("name"))
                            .and_then(Node::as_str)
                            == Some(name)
                    });
                    if !claimed {
                        return Ok(None);
                    }
                    self.claims.insert(name.to_owned());
                    return Ok(Some(Source::Shared {
                        key: format!("claim:{name}"),
                        host: None,
                    }));
                }
            },
        };
        let text = |source: &Node, key: &str| source.get(key).map(scalar_text).unwrap_or_default();
        if let Some(claim) = volume.get("persistentVolumeClaim") {
            let claim = text(claim, "claimName");
            if self.spec.volume_claim_templates.iter().any(|item| {
                item.get("metadata")
                    .and_then(|node| node.get("name"))
                    .and_then(Node::as_str)
                    == Some(claim.as_str())
            }) {
                self.claims.insert(claim.clone());
            }
            if !self.claims.contains(&claim) {
                if !self.options.assume_inputs {
                    return Err(Failure::unsupported(format!(
                        "volume {name}: existing claim {claim} requires an explicit host volume mapping"
                    )));
                }
                self.warn(format!(
                    "volume claim {claim} exists only in a cluster; the run starts it empty"
                ));
            }
            return Ok(Some(Source::Shared {
                key: format!("claim:{claim}"),
                host: None,
            }));
        }
        if let Some(host) = volume.get("hostPath") {
            let path = text(host, "path");
            if let Some(roots) = &self.options.policy.host_roots
                && (Path::new(&path)
                    .components()
                    .any(|part| part == Component::ParentDir)
                    || !roots
                        .iter()
                        .any(|root| confined(root, Path::new(&path)).is_ok()))
            {
                return Err(Failure::unsupported(format!(
                    "volume {name}: hostPath {path} is outside authorized roots"
                )));
            }
            let kind = text(host, "type");
            return Ok(Some(Source::Shared {
                key: format!("host:{path}"),
                host: Some(Host {
                    path,
                    file: kind.starts_with("File"),
                    create: kind.ends_with("OrCreate"),
                }),
            }));
        }
        if volume.get("emptyDir").is_some() {
            let pod = &self.nodes[index].name;
            return Ok(Some(Source::Shared {
                key: format!("pod:{pod}:{name}"),
                host: None,
            }));
        }
        if let Some(map) = volume.get("configMap") {
            let mut reference = KeyRef::of(map);
            reference.key.clear();
            return Ok(Some(Source::ConfigMap {
                reference,
                items: items(map),
            }));
        }
        if let Some(secret) = volume.get("secret") {
            let mut reference = KeyRef::of(secret);
            reference.name = text(secret, "secretName");
            return Ok(Some(Source::Secret {
                reference,
                items: items(secret),
            }));
        }
        if !self.options.assume_inputs {
            return Err(Failure::unsupported(format!(
                "volume {name}: this source requires an explicit host volume mapping"
            )));
        }
        self.warn(format!(
            "volume {name} is of a kind that needs a cluster; it acts like a claim of that name"
        ));
        Ok(Some(Source::Shared {
            key: format!("volume:{name}"),
            host: None,
        }))
    }

    /// Gives a task the volumes that `mounts` name: their files as inputs below the mount
    /// paths, and each mount that the task may write to as a directory output.
    pub(crate) fn mount_volumes(
        &mut self,
        index: usize,
        slot: usize,
        template: &Template,
        mounts: &[Node],
        task: &mut Task,
    ) -> Result<()> {
        for mount in mounts {
            let text = |key: &str| mount.get(key).map(scalar_text).unwrap_or_default();
            let (name, sub_path) = (text("name"), text("subPath"));
            let mut selected = PathBuf::new();
            for component in Path::new(&sub_path).components() {
                match component {
                    Component::Normal(part) => selected.push(part),
                    Component::CurDir => {}
                    _ => {
                        return Err(Failure::error(format!(
                            "volume {name} has invalid subPath {sub_path}"
                        )));
                    }
                }
            }
            let sub_path = selected.to_string_lossy().into_owned();
            let path = clean(&text("mountPath"));
            let read_only = matches!(
                mount.get("readOnly").map(|node| &node.value),
                Some(Yaml::Bool(true))
            );
            // The places inside this mount that other mounts cover.
            let covered: Vec<PathBuf> = (mounts.iter())
                .filter_map(|other| other.get("mountPath").map(scalar_text))
                .map(|other| PathBuf::from(clean(&other)))
                .filter_map(|other| other.strip_prefix(&path).ok().map(Path::to_owned))
                .filter(|inner| !inner.as_os_str().is_empty())
                .collect();
            let first = task.inputs.len();
            let Some(source) = self.volume(index, template, &name)? else {
                self.warn(format!(
                    "template {} mounts volume {name}, which neither the template nor the workflow declares; it is left out",
                    template.name
                ));
                continue;
            };
            let empty = |path: &str| Input {
                path: path.to_owned(),
                source: String::new(),
                directory: true,
                content: None,
                ..Default::default()
            };
            task.mounts.push(path.clone());
            match source {
                Source::Shared { key, host } => {
                    let before = task.inputs.len();
                    // A mounted host file is read, not written.
                    let mut file = host.as_ref().is_some_and(|host| host.file);
                    let host_input = host.as_ref().is_some_and(|host| !host.path.is_empty());
                    let declared = host.as_ref().map(|host| PathBuf::from(&host.path));
                    let mut host_folder = None;
                    if let Some(host) = host.filter(|host| !host.path.is_empty()) {
                        let selected = if sub_path.is_empty() {
                            PathBuf::from(&host.path)
                        } else {
                            Path::new(&host.path).join(&sub_path)
                        };
                        if Path::new(&host.path).exists() {
                            confined(Path::new(&host.path), &selected).map_err(Failure::error)?;
                        }
                        let exists = selected.exists();
                        if !sub_path.is_empty() && exists {
                            file = selected.is_file();
                        }
                        if exists || self.options.assume_inputs {
                            host_folder = Some(selected);
                        } else if !host.create {
                            return Err(Failure::error(format!(
                                "template {} mounts the host path {}, which does not exist on this machine",
                                template.name,
                                selected.display()
                            )));
                        }
                    }
                    let prefix = match sub_path.trim_matches('/') {
                        "" => String::new(),
                        folder => format!("{folder}/"),
                    };
                    // A real task gets a writable volume as one folder, so it can remove files;
                    // its changes are committed on completion, to the host for a host path. One
                    // that it only reads is such a folder where another mount covers files of it.
                    let apart = host_folder.as_ref().map_or(!covered.is_empty(), |folder| {
                        let mut places = covered.iter().map(|inner| folder.join(inner));
                        places.any(|place| match place.read_dir() {
                            Ok(mut entries) => entries.next().is_some(),
                            Err(_) => place.exists(),
                        })
                    });
                    let whole = !self.options.assume_inputs && !file && (!read_only || apart);
                    if let Some(selected) = host_folder.as_ref().filter(|_| !whole) {
                        task.inputs.push(Input {
                            path: path.clone(),
                            source: selected.to_string_lossy().into_owned(),
                            directory: !file,
                            content: None,
                            ..Default::default()
                        });
                    }
                    // Volume files are writable copies; mounted host paths stay read-only.
                    let writable = match read_only || (host_input && !whole) {
                        true => workflow_graph::Writable::No,
                        false => workflow_graph::Writable::Copy,
                    };
                    let files = self.volumes.get(&key).cloned().unwrap_or_default();
                    let mut given = Vec::new();
                    let mut start = None;
                    if whole {
                        let mut found = Vec::new();
                        if let Some(selected) =
                            host_folder.as_ref().filter(|folder| folder.is_dir())
                        {
                            walk(selected, selected, &mut found).map_err(|error| {
                                Failure::error(format!(
                                    "cannot read the host path {}: {error}",
                                    selected.display()
                                ))
                            })?;
                            let outward = found.iter().find(|(inside, _)| {
                                crate::archives::resolved(selected, Path::new(inside)).is_none()
                            });
                            if let Some((inside, _)) = outward {
                                return Err(Failure::error(format!(
                                    "the host path {} holds the link {inside}, which leads out of it",
                                    selected.display()
                                )));
                            }
                        }
                        let mut below: BTreeMap<String, PathBuf> = found.into_iter().collect();
                        below.extend(files.iter().filter_map(|(relative, location)| {
                            let inside = relative.strip_prefix(&prefix)?;
                            Some((inside.to_owned(), location.clone()))
                        }));
                        let below: Vec<(String, PathBuf)> = below.into_iter().collect();
                        let folder = (self.volume_copy(&below, host_folder.as_deref()))
                            .map_err(Failure::error)?;
                        given = (below.into_iter())
                            .map(|(inside, _)| format!("{prefix}{inside}"))
                            .collect();
                        start = Some(folder.clone());
                        task.inputs.push(Input {
                            path: path.clone(),
                            source: folder.to_string_lossy().into_owned(),
                            directory: true,
                            writable,
                            ..Default::default()
                        });
                    }
                    for (relative, location) in files.into_iter().filter(|_| !whole) {
                        if file && relative == sub_path {
                            task.inputs.push(Input {
                                path: path.clone(),
                                source: location.to_string_lossy().into_owned(),
                                writable,
                                ..Default::default()
                            });
                            continue;
                        }
                        if let Some(inside) = relative.strip_prefix(&prefix) {
                            given.push(relative.clone());
                            task.inputs.push(Input {
                                executable: false,
                                path: below(&path, inside),
                                source: location.to_string_lossy().into_owned(),
                                directory: false,
                                content: None,
                                writable,
                                ..Default::default()
                            });
                        }
                    }
                    if task.inputs.len() == before {
                        task.inputs.push(empty(&path));
                    }
                    // A mount behind a link lies where the link leads. As in a cluster, the task
                    // does not get what the mount covers.
                    let hidden = (covered.iter())
                        .flat_map(|inner| {
                            let start = start.as_deref();
                            let place = start.and_then(|start| {
                                Some(resolved(start, inner.parent()?)?.join(inner.file_name()?))
                            });
                            if let Some(start) = start.filter(|_| place.is_some()) {
                                discard(&start.join(inner));
                            }
                            std::iter::once(inner.clone()).chain(place)
                        })
                        .collect();
                    if !read_only && !file {
                        task.outputs
                            .push(format!("{}/", path.trim_end_matches('/')));
                        self.nodes[index].written.push(Written {
                            slot,
                            key,
                            path: path.clone(),
                            sub_path: prefix,
                            given,
                            start: start.clone(),
                            hidden,
                        });
                    }
                    if let (Some(host), Some(folder)) = (declared, host_folder)
                        && !self.options.assume_inputs
                    {
                        self.note_private(&host, &folder, start.as_deref());
                    }
                }
                Source::ConfigMap { reference, items } => {
                    let found = config_map(
                        &self.library,
                        &self.document.path,
                        self.document.namespace(),
                        &reference.name,
                    );
                    let Some(entries) = found else {
                        if !reference.optional {
                            let message = format!(
                                "volume {name} of template {} reads ConfigMap {}, which none of the loaded documents (the workflow file, the configs and the repository) holds",
                                template.name, reference.name
                            );
                            if !self.options.assume_inputs {
                                return Err(Failure::error(message));
                            }
                            self.warn(format!("{message}; a simulated run mounts an empty folder"));
                        }
                        task.inputs.push(empty(&path));
                        continue;
                    };
                    let wanted: Vec<(String, String)> = if items.is_empty() {
                        entries
                            .iter()
                            .map(|(key, _)| (key.clone(), key.clone()))
                            .collect()
                    } else {
                        items
                    };
                    let before = task.inputs.len();
                    for (key, file) in wanted {
                        if let Some((_, value)) = entries.iter().find(|(known, _)| *known == key) {
                            task.inputs.push(Input {
                                path: below(&path, &file),
                                source: String::new(),
                                directory: false,
                                content: Some(value.clone()),
                                ..Default::default()
                            });
                        } else if !reference.optional {
                            let message = format!(
                                "volume {name} of template {} requires missing ConfigMap {} key {key}",
                                template.name, reference.name
                            );
                            if !self.options.assume_inputs {
                                return Err(Failure::error(message));
                            }
                            self.warn(message);
                        }
                    }
                    if task.inputs.len() == before {
                        task.inputs.push(empty(&path));
                    }
                }
                Source::Secret { reference, items } => {
                    if items.is_empty() {
                        let message = format!(
                            "volume {name} of template {} reads Secret {}",
                            template.name, reference.name
                        );
                        if !self.options.assume_inputs && !reference.optional {
                            return Err(Failure::error(format!(
                                "{message}; uwe has no secret store yet, so a real run cannot give it to a task"
                            )));
                        }
                        self.warn(format!(
                            "{message}, whose keys only a secret store knows; the task gets an empty folder"
                        ));
                        task.inputs.push(empty(&path));
                    }
                    for (key, file) in items {
                        let what = format!("file {file} of volume {name}");
                        let reference = KeyRef {
                            key,
                            ..reference.clone()
                        };
                        let value = self.secret(&what, &reference)?;
                        task.inputs.push(Input {
                            path: below(&path, &file),
                            source: String::new(),
                            directory: false,
                            content: Some(value),
                            ..Default::default()
                        });
                    }
                }
            }
            let own = task.inputs.split_off(first);
            task.inputs.extend(own.into_iter().filter(|input| {
                let inside = Path::new(&input.path).strip_prefix(&path);
                !inside.is_ok_and(|inside| covered.iter().any(|inner| inside.starts_with(inner)))
            }));
        }
        Ok(())
    }

    /// A new folder that holds the files of a volume, linked from the store where it can. Those of
    /// a `host` path are copies, as anyone may write to such a file while the task runs.
    fn volume_copy(
        &mut self,
        files: &[(String, PathBuf)],
        host: Option<&Path>,
    ) -> std::result::Result<PathBuf, String> {
        let failed = |error: std::io::Error| format!("cannot copy a volume for a task: {error}");
        let folder = self.private_folder().map_err(failed)?;
        for (inside, location) in files {
            let target = folder.join(inside);
            confined(&folder, &target)?;
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(failed)?;
            }
            if std::fs::symlink_metadata(location).is_ok_and(|meta| meta.is_symlink()) {
                let link = std::fs::read_link(location).map_err(failed)?;
                std::os::unix::fs::symlink(link, &target).map_err(failed)?;
            } else if host.is_some_and(|host| location.starts_with(host))
                || std::fs::hard_link(location, &target).is_err()
            {
                std::fs::copy(location, &target).map_err(failed)?;
            }
        }
        Ok(folder)
    }

    /// Notes which files of a `folder` of a `host` path not everybody may read, with all folders
    /// up to that path counted in. A task got them as they are in `start`, or as they are there.
    fn note_private(&mut self, host: &Path, folder: &Path, start: Option<&Path>) {
        let (Ok(host), Ok(folder)) = (host.canonicalize(), folder.canonicalize()) else {
            return;
        };
        let mut files = Vec::new();
        if walk(&folder, &folder, &mut files).is_err() {
            files.push((String::new(), folder));
        }
        for (inside, file) in files {
            let ways = (file.ancestors()).take_while(|way| way.starts_with(&host));
            let open = (ways.filter_map(|way| way.metadata().ok())).fold(0o777, |open, found| {
                let bits = found.mode() >> if found.is_dir() { 0 } else { 2 };
                open & (0o700 | (7 * (bits & 0o011)))
            });
            let Ok(found) = file.metadata() else { continue };
            let content = start.map_or(file.clone(), |start| start.join(&inside));
            if open != 0o777 && found.is_file() && found.len() > 0 && content.exists() {
                let key = (found.len(), file, found.modified().ok());
                // A copy that a task got stays as it is; the file on the host may change.
                if start.is_some() || !self.private.contains_key(&key) {
                    (self.private).insert(key, (content, OnceCell::new(), open));
                }
            }
        }
    }

    /// Takes the files that the tasks of a node wrote into their volumes. In a real run, the
    /// files written into a host path go back to that path on this machine; a simulated run never
    /// writes there.
    pub(crate) fn keep_written(&mut self, index: usize) -> std::result::Result<(), String> {
        let written = self.nodes[index].written.clone();
        for mount in written {
            let Some(Some(outcome)) = self.nodes[index].outcomes.get(mount.slot).cloned() else {
                continue;
            };
            let asked = self.emitted_outputs(index, mount.slot);
            let simulated = self.options.assume_inputs;
            let found = output_at(outcome.files.iter(), &asked, &mount.path, simulated);
            let Some(OutputFile { location, .. }) = found.filter(|file| file.directory) else {
                continue;
            };
            let location = match &self.files {
                Some(files) => files.local(location).map_err(|error| error.to_string())?,
                None => PathBuf::from(location),
            };
            let mut files = Vec::new();
            walk(&location, &location, &mut files).map_err(|error| error.to_string())?;
            let hidden = |inside: &str| {
                (mount.hidden.iter()).any(|place| Path::new(inside).starts_with(place))
            };
            files.retain(|(relative, _)| !hidden(relative));
            // Only what the task changed goes on, as on a shared host path, where siblings
            // that run at the same time keep each other's changes.
            let (mut folders, mut notes) = (BTreeSet::new(), BTreeSet::new());
            if let Some(start) = &mount.start {
                files.retain(|(relative, _)| {
                    let Some(place) = changed(start, &location, Path::new(relative)) else {
                        return false;
                    };
                    let own = place == Path::new(relative);
                    if !own {
                        folders.insert(place);
                    }
                    own
                });
            }
            let host = mount
                .key
                .strip_prefix("host:")
                .filter(|_| !self.options.assume_inputs)
                .map(PathBuf::from);
            let selected = host.as_ref().map(|host| host.join(&mount.sub_path));
            if let Some(host) = &host {
                std::fs::create_dir_all(host).map_err(|error| error.to_string())?;
                confined(host, selected.as_ref().unwrap())?;
            }
            let volume = self.volumes.entry(mount.key.clone()).or_default();
            // What someone else than a task of the run changed meanwhile stays. A path that
            // leaves the host path fails below.
            let known = volume.clone();
            let free = |inside: &str| {
                let (Some(selected), Some(start)) = (&selected, &mount.start) else {
                    return true;
                };
                let now = selected.join(inside);
                let mine = known.get(&format!("{}{inside}", mount.sub_path));
                let places = [start.join(inside), location.join(inside)];
                std::fs::symlink_metadata(&now).is_err()
                    || confined(selected, now.parent().unwrap_or(selected)).is_err()
                    || places.iter().chain(mine).any(|place| same(&now, place))
            };
            let folder = |inside: &str| {
                let place = selected.as_ref().map(|selected| selected.join(inside));
                place.is_some_and(|place| place.is_dir() && !place.is_symlink())
            };
            let note = |inside: &str| match folder(inside) {
                true => format!("the folder {inside} stays, as the task put a file in its place"),
                false => format!("{inside} changed while the task ran; it stays"),
            };
            for (relative, _) in files.extract_if(.., |(relative, _)| !free(relative)) {
                notes.insert(note(&relative));
            }
            for link in folders.extract_if(.., |link| !free(&link.to_string_lossy())) {
                notes.insert(note(&link.to_string_lossy()));
            }
            // Whether another task changed or removed a file since this one got it.
            let raced = |inside: &str| {
                let there = |root: &Option<PathBuf>| {
                    (root.as_ref()).is_some_and(|root| root.join(inside).symlink_metadata().is_ok())
                };
                match (
                    known.get(&format!("{}{inside}", mount.sub_path)),
                    &mount.start,
                ) {
                    (Some(other), Some(start)) => !same(other, &start.join(inside)),
                    (_, start) => there(start) && !there(&selected),
                }
            };
            let twice = |inside: &str| {
                format!(
                    "{inside} was changed or removed twice at the same time; only the last change stays"
                )
            };
            for (relative, file) in &files {
                let other = known.get(&format!("{}{relative}", mount.sub_path));
                if raced(relative) && !other.is_some_and(|other| same(other, file)) {
                    notes.insert(twice(relative));
                }
            }
            let places = (files.iter().map(|(relative, _)| Path::new(relative)))
                .chain(folders.iter().map(PathBuf::as_path));
            for place in places.filter(|place| !location.join(place).is_symlink()) {
                if (mount.start.as_ref()).is_some_and(|start| start.join(place).is_symlink()) {
                    let name = place.display();
                    notes.insert(format!(
                        "the task changed the link {name}; it is a copy now"
                    ));
                }
            }
            // The mount shows the task's view at its end: files it got and no longer has were
            // removed or renamed. Simulated tasks show only what they make.
            if let (Some(host), Some(selected)) = (&host, &selected) {
                let changed: Vec<(PathBuf, PathBuf)> = (files.iter())
                    .map(|(relative, file)| {
                        (
                            file.clone(),
                            host.join(format!("{}{relative}", mount.sub_path)),
                        )
                    })
                    .chain((folders.iter()).map(|link| (location.join(link), selected.join(link))))
                    .collect();
                write_back(&changed, selected, &self.private)?;
            }
            if !self.options.assume_inputs {
                for relative in &mount.given {
                    let inside = relative.strip_prefix(&mount.sub_path).unwrap_or(relative);
                    if hidden(inside) {
                        continue;
                    }
                    match std::fs::symlink_metadata(location.join(inside)) {
                        // A file in the place of a folder does not go back, so its files stay.
                        Err(error)
                            if host.is_some()
                                && error.kind() == std::io::ErrorKind::NotADirectory =>
                        {
                            continue;
                        }
                        Err(_) => {}
                        Ok(_) => continue,
                    }
                    if (mount.start.as_ref()).is_some_and(|start| unseen(start, &location, inside))
                    {
                        notes.insert(format!(
                            "the link {inside} stays, also if the task removed it"
                        ));
                        continue;
                    }
                    if !free(inside) {
                        notes.insert(note(inside));
                        continue;
                    }
                    if known.contains_key(relative) && raced(inside) {
                        notes.insert(twice(inside));
                    }
                    volume.remove(relative);
                    // On a real host path, the task removed the file of the host.
                    if let (Some(host), Some(selected)) = (&host, &selected) {
                        let target = host.join(relative);
                        confined(selected, target.parent().unwrap_or(selected))?;
                        match std::fs::remove_file(&target) {
                            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                                return Err(format!(
                                    "cannot remove {} from the host path: {error}",
                                    target.display()
                                ));
                            }
                            _ => {}
                        }
                        // Folders that the task removed too go, if nothing else is in them.
                        let mut parent = Path::new(inside).parent();
                        while let Some(folder) =
                            parent.filter(|folder| !folder.as_os_str().is_empty())
                        {
                            if location.join(folder).exists() {
                                break;
                            }
                            let _ = std::fs::remove_dir(selected.join(folder));
                            parent = folder.parent();
                        }
                    }
                }
            }
            for (relative, file) in files {
                volume.insert(format!("{}{relative}", mount.sub_path), file);
            }
            for note in notes {
                self.warn(format!("volume at {}: {note}", mount.path));
            }
        }
        let outcomes = &self.nodes[index].outcomes;
        let pending: Vec<_> = self.nodes[index]
            .written
            .iter()
            .filter(|mount| !matches!(outcomes.get(mount.slot), Some(Some(_))))
            .cloned()
            .collect();
        self.nodes[index].written = pending;
        Ok(())
    }
}

/// Copies the files that a task wrote into a host path to that path, over files of the same
/// name. All copies are made beside their targets first and then renamed into place, so that
/// a failed copy leaves the host path as it was.
fn write_back(
    files: &[(PathBuf, PathBuf)],
    root: &Path,
    private: &Privates,
) -> std::result::Result<(), String> {
    let failed = |target: &Path, error: std::io::Error| {
        format!(
            "cannot write {} back to the host path: {error}",
            target.display()
        )
    };
    let mut staged = Vec::new();
    let mut result = Ok(());
    for (index, (file, target)) in files.iter().enumerate() {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let copy = target.with_file_name(format!(".{name}.uwe-{}-{index}", std::process::id()));
        result = confined(root, target.parent().unwrap_or(root)).and_then(|()| {
            stage_copy(file, &copy, target, private).map_err(|error| failed(target, error))
        });
        if result.is_err() {
            discard(&copy);
            break;
        }
        staged.push((copy, target));
    }
    if result.is_ok() {
        for (copy, target) in &staged {
            // A folder cannot take the place of a link at once.
            if copy.is_dir() && target.is_symlink() {
                let _ = std::fs::remove_file(target);
            }
            result = std::fs::rename(copy, target).map_err(|error| failed(target, error));
            if result.is_err() {
                break;
            }
        }
    }
    for (copy, _) in &staged {
        discard(copy);
    }
    result
}

/// Removes a file, a link or the copy of a folder.
fn discard(path: &Path) {
    let _ = std::fs::remove_file(path).or_else(|_| std::fs::remove_dir_all(path));
}

/// Copies a file, a folder or a link to `copy`. The file keeps the mode of the one at `target`,
/// also as a program when the task made it one; a new file stays writable. What a private file
/// holds stays private.
fn stage_copy(file: &Path, copy: &Path, target: &Path, private: &Privates) -> std::io::Result<()> {
    if let Some(parent) = copy.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let metadata = std::fs::symlink_metadata(file)?;
    if metadata.is_symlink() {
        return std::os::unix::fs::symlink(std::fs::read_link(file)?, copy);
    }
    if metadata.is_dir() {
        std::fs::create_dir(copy)?;
        for entry in std::fs::read_dir(file)? {
            let name = entry?.file_name();
            stage_copy(
                &file.join(&name),
                &copy.join(&name),
                &target.join(&name),
                private,
            )?;
        }
        return Ok(());
    }
    // Nobody else may read the copy before it has the mode of a private file.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    std::io::copy(&mut std::fs::File::open(file)?, &mut options.open(copy)?)?;
    let made = metadata.permissions().mode();
    let old = std::fs::symlink_metadata(target)
        .ok()
        .filter(|known| known.is_file());
    let mode = match old.map(|known| known.permissions().mode()) {
        Some(mode) if made & 0o100 != 0 && mode & 0o111 == 0 => mode | (mode & 0o444) >> 2,
        Some(mode) => mode,
        None => made | 0o200,
    };
    let own = LazyCell::new(|| digest(file).ok());
    let from = |size: u64| (size, PathBuf::new(), None);
    // Nothing tells what a private file held that changed since a task read it.
    let gone = |place: &Path, start: &Path, then| {
        let now = place.metadata().and_then(|known| known.modified()).ok();
        place == start && now != then
    };
    let mode = (private.range(from(metadata.len())..from(metadata.len() + 1)))
        .filter(|((_, place, then), (start, known, _))| {
            gone(place, start, *then) || *known.get_or_init(|| digest(start).ok()) == *own
        })
        .fold(mode, |mode, (_, (.., open))| mode & open);
    std::fs::set_permissions(copy, std::fs::Permissions::from_mode(mode))
}

/// Where the link at `link` below `root` leads, as a path from `root`.
fn target_of(root: &Path, link: &Path) -> PathBuf {
    let target = std::fs::read_link(root.join(link)).unwrap_or_default();
    link.parent().unwrap_or(Path::new("")).join(target)
}

/// What a task changed at `relative` of a volume that it got as `start` and gave back as `end`:
/// the file itself, or a link to a folder on the way. An executor gives back what a link leads
/// to, so a link is as it was where that is the same as before or as at its target.
fn changed(start: &Path, end: &Path, relative: &Path) -> Option<PathBuf> {
    let (file, before) = (end.join(relative), start.join(relative));
    if same(&file, &before) {
        return None;
    }
    let mut ways: Vec<&Path> = relative.ancestors().collect();
    ways.reverse();
    let Some(link) = ways.into_iter().find(|way| start.join(way).is_symlink()) else {
        return Some(relative.to_owned());
    };
    let rest = relative.strip_prefix(link).unwrap_or(link);
    let through: PathBuf = target_of(start, link).join(rest).components().collect();
    let resolved = crate::archives::resolved(start, relative).map(|place| end.join(place));
    let places = [
        before.canonicalize().ok(),
        Some(end.join(through)),
        resolved,
    ];
    let kept = places.iter().flatten().any(|place| same(&file, place));
    (!kept).then(|| link.to_owned())
}

/// Whether `inside` is a link that no executor gives back, so that nothing tells whether the
/// task removed it: one to a folder that is gone, to nothing or to a folder that holds it.
fn unseen(start: &Path, end: &Path, inside: &str) -> bool {
    let (link, path) = (start.join(inside), Path::new(inside));
    let around = crate::archives::resolved(start, path).is_none_or(|place| path.starts_with(place));
    let gone = !end.join(target_of(start, path)).exists();
    link.is_symlink() && !link.is_file() && (around || gone)
}

/// Whether a task left a file or link as it got it.
fn same(file: &Path, start: &Path) -> bool {
    let (Ok(left), Ok(right)) = (
        std::fs::symlink_metadata(file),
        std::fs::symlink_metadata(start),
    ) else {
        return false;
    };
    if left.is_symlink() || right.is_symlink() {
        return left.is_symlink()
            && right.is_symlink()
            && std::fs::read_link(file).ok() == std::fs::read_link(start).ok();
    }
    if (left.dev(), left.ino()) == (right.dev(), right.ino()) {
        return true;
    }
    left.len() == right.len() && equal_bytes(file, start).unwrap_or(false)
}

fn equal_bytes(left: &Path, right: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (mut left, mut right) = (
        std::io::BufReader::new(std::fs::File::open(left)?),
        std::io::BufReader::new(std::fs::File::open(right)?),
    );
    let (mut one, mut two) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let count = left.read(&mut one)?;
        if count == 0 {
            return Ok(right.read(&mut two[..1])? == 0);
        }
        right.read_exact(&mut two[..count])?;
        if one[..count] != two[..count] {
            return Ok(false);
        }
    }
}

fn confined(root: &Path, target: &Path) -> std::result::Result<(), String> {
    let root = root.canonicalize().map_err(|error| error.to_string())?;
    let mut existing = target;
    while std::fs::symlink_metadata(existing).is_err() {
        existing = existing
            .parent()
            .ok_or_else(|| format!("invalid host path {}", target.display()))?;
    }
    let resolved = existing.canonicalize().map_err(|error| error.to_string())?;
    if !resolved.starts_with(&root) {
        return Err(format!(
            "host path {} escapes {}",
            target.display(),
            root.display()
        ));
    }
    Ok(())
}

/// The files and links below a directory, by their path relative to `root`; links are never
/// followed, so that a link to a folder is not read as one.
fn walk(root: &Path, directory: &Path, files: &mut Vec<(String, PathBuf)>) -> std::io::Result<()> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    paths.sort();
    for path in paths {
        if std::fs::symlink_metadata(&path)?.is_dir() {
            walk(root, &path, files)?;
        } else if let Ok(relative) = path.strip_prefix(root) {
            files.push((relative.to_string_lossy().into_owned(), path));
        }
    }
    Ok(())
}

/// Private files by size, path and last change: where their content is, its digest once one was
/// needed, and the rights that it may have under another name.
pub(crate) type Privates =
    BTreeMap<(u64, PathBuf, Option<SystemTime>), (PathBuf, OnceCell<Option<String>>, u32)>;

/// A map from the key of a volume to its files, by path in the volume.
pub(crate) type Volumes = BTreeMap<String, BTreeMap<String, PathBuf>>;
