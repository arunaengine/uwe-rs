//! Hashes or stages task inputs while preserving side-effect-free cache lookups.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use content_store::Store;
use task_model::{Digest, FileKind, InputFile, Tree, TreeEntry};
use workflow_graph::{Input, Writable};

use crate::outputs::{self, Found};
use crate::runner::{Passed, Source};
use crate::{RunnerError, Settings};

/// What the digests of inputs are made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// A run: literal content and directory manifests go into the store, remote inputs are
    /// downloaded, and local inputs are copied before hashing or importing.
    Run,
    /// A lookup of the cache: digests only. A remote input that is not downloaded yet cannot
    /// be known.
    Look,
}

/// Makes the digests of the inputs of tasks.
pub(crate) struct Inputs<'a> {
    pub(crate) store: &'a Store,
    pub(crate) settings: &'a Settings,
    pub(crate) references: &'a crate::References,
    pub(crate) mode: Mode,
    pub(crate) snapshots: Snapshots,
    /// Which remote inputs whose provider knows their verified digest and a direct reference
    /// stay where they lie, as the workers of the backend fetch them themselves.
    pub(crate) direct: Direct<'a>,
    /// The cache namespace of the tenant of the run, as [`crate::request::tenant`] names it.
    pub(crate) tenant: &'a str,
}

/// Which remote inputs with a verified digest and a direct reference stay where they lie.
#[derive(Clone, Copy)]
pub(crate) enum Direct<'a> {
    /// None: the backend gets each input as a local file.
    Never,
    /// All of them, as a cache lookup reads no bytes.
    Any,
    /// Those that the workers of this backend fetch themselves.
    Backend(&'a dyn executor::DynBackend),
}

impl Direct<'_> {
    fn takes(&self, reference: &storage::DirectRef) -> bool {
        match self {
            Direct::Never => false,
            Direct::Any => true,
            Direct::Backend(backend) => backend.supports_direct(reference),
        }
    }
}

/// The private copies of the inputs of a request, in `input-snapshots/<run>/` of the
/// downloads. They go with the last clone of the request; `uwe clean` removes the copies
/// of runs that ended without removing them.
#[derive(Clone, Debug)]
pub(crate) struct Snapshots {
    folder: PathBuf,
    made: Arc<Mutex<Vec<tempfile::TempDir>>>,
}

impl Snapshots {
    pub(crate) fn new(settings: &Settings, run: &str) -> Snapshots {
        let run = crate::runner::segment(run);
        Snapshots {
            folder: settings.downloads.join("input-snapshots").join(run),
            made: Arc::default(),
        }
    }

    /// A new private folder that lives as long as these snapshots.
    pub(crate) async fn folder(&self) -> Result<PathBuf, RunnerError> {
        for folder in [self.folder.parent().expect("a parent"), &self.folder] {
            tokio::fs::create_dir_all(folder).await?;
            tokio::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).await?;
        }
        let made = tempfile::tempdir_in(&self.folder)?;
        let path = made.path().to_owned();
        let mut all = self
            .made
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        all.push(made);
        Ok(path)
    }
}

impl Inputs<'_> {
    /// Whether local inputs go into the store too, as tasks on another machine need.
    fn imported(&self) -> bool {
        self.mode == Mode::Run && self.settings.import_inputs
    }

    /// The digest of literal content, like a task script.
    pub(crate) async fn bytes(&self, bytes: &[u8]) -> Result<Digest, RunnerError> {
        match self.mode {
            Mode::Run => Ok(self
                .store
                .put_content(Bytes::copy_from_slice(bytes))
                .await?),
            Mode::Look => Ok(Digest::sha256(bytes)),
        }
    }

    /// The digest and size of a local file, which goes into the store too when the runner
    /// imports inputs.
    async fn file(&self, file: &Path) -> Result<(Digest, u64), RunnerError> {
        if self.imported() {
            return Ok(self.store.put_file(file).await?);
        }
        self.hash(file).await
    }

    /// The digest and size of a local file: from the cache of digests when the file did not
    /// change since a run read it, else read now.
    async fn hash(&self, file: &Path) -> Result<(Digest, u64), RunnerError> {
        match &self.settings.digests {
            Some(digests) if self.mode == Mode::Run => Ok(digests.hash(file).await?),
            _ => Ok(content_store::hash_file(file).await?),
        }
    }

    /// What a task reads of a local input: content that nothing changes any more where it is,
    /// else a private copy, so that the task reads the bytes that were hashed. A store that
    /// takes the input in copies those bytes itself.
    async fn private(
        &self,
        source: &Path,
        directory: bool,
        siblings: &BTreeMap<PathBuf, PathBuf>,
    ) -> Result<PathBuf, RunnerError> {
        let source = std::fs::canonicalize(source)?;
        if let Some(copy) = siblings.get(&source) {
            return Ok(copy.clone());
        }
        if self.imported() || self.immutable(&source) {
            return Ok(source);
        }
        self.snapshot(&source, directory, None).await
    }

    /// Whether nothing changes a file or directory any more: an output or content of the local
    /// store, or a download, which is complete when it gets its name and never written again.
    fn immutable(&self, path: &Path) -> bool {
        let inside = |root: &Path| {
            let root = std::fs::canonicalize(root).ok()?;
            path.strip_prefix(root).ok().map(Path::to_owned)
        };
        if let Some(location) = self.store.local_path("").and_then(|root| inside(&root)) {
            let kinds = ["runs", "cas", "directory-snapshots"];
            return kinds.iter().any(|kind| location.starts_with(kind));
        }
        inside(&self.settings.downloads).is_some_and(|location| {
            let parts: Vec<_> = location.iter().map(|part| part.to_string_lossy()).collect();
            matches!(parts.as_slice(), [bundle, file] if bundle.starts_with("v2-") && file == "content")
        })
    }

    /// A private copy that lives as long as the request; `destination` puts it in a folder
    /// that the caller made with [`Snapshots::folder`].
    async fn snapshot(
        &self,
        source: &Path,
        directory: bool,
        destination: Option<&Path>,
    ) -> Result<PathBuf, RunnerError> {
        if self.mode == Mode::Look {
            return Ok(std::fs::canonicalize(source)?);
        }
        let path = match destination {
            Some(path) => path.to_owned(),
            None => self.snapshots.folder().await?.join("input"),
        };
        if directory {
            tokio::fs::create_dir(&path).await?;
            for found in outputs::walk(source, outputs::Reach::Inside).await? {
                match found {
                    Found::File {
                        relative,
                        path: source,
                        ..
                    } => {
                        let target = path.join(relative);
                        tokio::fs::create_dir_all(target.parent().expect("a parent")).await?;
                        tokio::fs::copy(&source, &target).await?;
                    }
                    Found::EmptyDirectory { relative } => {
                        tokio::fs::create_dir_all(path.join(relative)).await?;
                    }
                    Found::Symlink { relative, target } => {
                        let link = path.join(relative);
                        tokio::fs::create_dir_all(link.parent().expect("a parent")).await?;
                        tokio::fs::symlink(target, link).await?;
                    }
                }
            }
        } else {
            tokio::fs::copy(source, &path).await?;
        }
        readable_snapshot(path.parent().expect("a snapshot parent")).await?;
        Ok(tokio::fs::canonicalize(path).await?)
    }

    /// Preserves source siblings using only declared inputs, with a key for their layout.
    pub(crate) async fn siblings(
        &self,
        inputs: &[Input],
    ) -> Result<(BTreeMap<PathBuf, PathBuf>, Option<Digest>), RunnerError> {
        let mut groups: BTreeMap<PathBuf, Vec<(usize, PathBuf)>> = BTreeMap::new();
        for (index, input) in inputs.iter().enumerate() {
            if input.content.is_some()
                || matches!(input.writable, Writable::InPlace | Writable::Shared)
                || input.source.contains("://")
                || !Path::new(&input.source).exists()
            {
                continue;
            }
            let source = std::fs::canonicalize(&input.source)?;
            if self.references.contains(&source) {
                continue;
            }
            if let Some(parent) = source.parent() {
                groups
                    .entry(parent.to_owned())
                    .or_default()
                    .push((index, source));
            }
        }
        let mut copies = BTreeMap::new();
        let mut layout = Vec::new();
        for members in groups.values().filter(|members| members.len() > 1) {
            layout.push(
                members
                    .iter()
                    .map(|(index, source)| {
                        (
                            *index,
                            source
                                .file_name()
                                .expect("a child")
                                .to_string_lossy()
                                .into_owned(),
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            // Files that never change, or that go into the store, are read where they are.
            let fixed = members.iter().all(|(_, source)| self.immutable(source));
            if self.mode == Mode::Look || self.imported() || fixed {
                continue;
            }
            let parent = self.snapshots.folder().await?.join("input");
            tokio::fs::create_dir(&parent).await?;
            for (_, source) in members {
                if copies.contains_key(source) {
                    continue;
                }
                let target = parent.join(source.file_name().expect("a child"));
                let copy = self
                    .snapshot(source, source.is_dir(), Some(&target))
                    .await?;
                copies.insert(source.clone(), copy);
            }
        }
        layout.sort();
        let digest = (!layout.is_empty()).then(|| Digest::sha256(format!("{layout:?}").as_bytes()));
        Ok((copies, digest))
    }

    /// The digest of a directory manifest, like the one of an empty directory.
    pub(crate) async fn tree(&self, tree: &Tree) -> Result<Digest, RunnerError> {
        match self.mode {
            Mode::Run => Ok(self.store.put_tree(tree).await?),
            Mode::Look => Ok(tree.digest()?),
        }
    }

    /// The digest of the manifest of a local directory, and the size of its files.
    pub(crate) async fn directory(&self, directory: &Path) -> Result<(Digest, u64), RunnerError> {
        let mut entries = Vec::new();
        for found in outputs::walk(directory, outputs::Reach::Inside).await? {
            entries.push(match found {
                Found::File {
                    relative,
                    path,
                    executable,
                } => {
                    let (digest, size) = self.file(&path).await?;
                    TreeEntry::File {
                        path: relative,
                        digest,
                        size,
                        executable,
                    }
                }
                Found::EmptyDirectory { relative } => TreeEntry::EmptyDirectory { path: relative },
                Found::Symlink { relative, target } => TreeEntry::Symlink {
                    path: relative,
                    target,
                },
            });
        }
        let tree = Tree { entries };
        let size = tree.size();
        Ok((self.tree(&tree).await?, size))
    }

    /// The local copy of a remote file: downloaded once for a run; for a lookup only one that
    /// an earlier run downloaded.
    async fn remote(&self, source: &str) -> Result<PathBuf, RunnerError> {
        let downloads = &self.settings.downloads;
        match self.mode {
            Mode::Run => Ok(self.settings.storage.fetch(source, downloads).await?),
            Mode::Look => {
                let copy = (self.settings.storage)
                    .current_path(source, downloads)
                    .await?;
                match tokio::fs::try_exists(&copy).await {
                    Ok(true) => Ok(copy),
                    _ => Err(RunnerError::NotDownloaded(source.to_owned())),
                }
            }
        }
    }

    /// Materializes shared-only inputs into the local store for runs; cache lookups download
    /// nothing.
    async fn taken_into_folder(&self, input: &Input) -> Result<Option<Input>, RunnerError> {
        let shared = self.store.shared().is_some()
            && !matches!(input.writable, Writable::InPlace | Writable::Shared);
        let decoded = input
            .source
            .strip_prefix("file://")
            .map(storage::address::decode);
        let source = decoded.as_deref().unwrap_or(&input.source);
        let location = shared.then(|| self.store.location_of(source)).flatten();
        let Some(location) = location else {
            return Ok(None);
        };
        if location.starts_with("directory-snapshots/") {
            return Ok(None);
        }
        let path = match self.mode {
            Mode::Run => self.store.local_file(&location).await?,
            Mode::Look => match self.store.cached_directory(&location).await? {
                Some(digest) => self
                    .store
                    .local_path(&content_store::layout::directory_snapshot(&digest))
                    .map(|path| path.join("input"))
                    .filter(|path| path.is_dir()),
                None => self
                    .store
                    .local_path(&location)
                    .filter(|path| path.is_file()),
            },
        };
        let Some(path) = path else {
            return Ok(None);
        };
        if path.as_os_str() == std::ffi::OsStr::new(source) {
            return Ok(None);
        }
        Ok(Some(Input {
            source: path.to_string_lossy().into_owned(),
            ..input.clone()
        }))
    }

    /// An input by its digest, and where its content comes from: literal content, a local
    /// directory or a local file.
    pub(crate) async fn input(
        &self,
        input: &Input,
        siblings: &BTreeMap<PathBuf, PathBuf>,
    ) -> Result<(InputFile, Source), RunnerError> {
        if let Some(local) = self.taken_into_folder(input).await? {
            return Box::pin(self.input(&local, siblings)).await;
        }
        let decoded = input
            .source
            .strip_prefix("file://")
            .map(storage::address::decode);
        let source = Path::new(decoded.as_deref().unwrap_or(&input.source));
        if input.content.is_none()
            && (!input.source.contains("://") || decoded.is_some())
            && !input.source.is_empty()
            && let Some((source, digest, kind)) = self.references.find(source).await?
        {
            if matches!(input.writable, Writable::InPlace | Writable::Shared) {
                return Err(RunnerError::NotInPlace(input.source.clone()));
            }
            if kind == FileKind::Directory {
                self.tree(
                    self.references
                        .tree(&digest)
                        .expect("a verified reference tree"),
                )
                .await?;
            }
            let executable = input.executable
                || (input.writable != Writable::Copy
                    && kind == FileKind::File
                    && std::fs::metadata(&source)?.permissions().mode() & 0o111 != 0);
            return Ok((
                InputFile {
                    path: input.path.clone(),
                    kind,
                    digest,
                    executable,
                    writable: input.writable == Writable::Copy,
                },
                Source::Local(source),
            ));
        }
        if matches!(input.writable, Writable::InPlace | Writable::Shared) {
            if input.source.contains("://") || input.content.is_some() {
                return Err(RunnerError::NotInPlace(input.source.clone()));
            }
            let place = std::fs::canonicalize(source).map_err(|error| {
                std::io::Error::new(error.kind(), format!("{}: {error}", source.display()))
            })?;
            let kind = match place.is_dir() {
                true => FileKind::Directory,
                false => FileKind::File,
            };
            let file = InputFile {
                path: input.path.clone(),
                kind,
                digest: Digest::sha256(place.to_string_lossy().as_bytes()),
                executable: false,
                writable: true,
            };
            return Ok((file, Source::InPlace(place)));
        }
        let imported = self.imported();
        let mut executable = input.executable;
        let local = |path| {
            if imported {
                Source::Stored
            } else {
                Source::Local(path)
            }
        };
        let (kind, digest, from) = match &input.content {
            Some(content) => (
                FileKind::File,
                self.bytes(content.as_bytes()).await?,
                Source::Content,
            ),
            None if input.source.contains("://") && input.directory => {
                let manifest = self.settings.storage.tree_manifest(&input.source).await?;
                checked_tree(&manifest, &input.source)?;
                let taken = (manifest.files.iter()).all(|file| {
                    file.direct
                        .as_ref()
                        .is_some_and(|found| self.direct.takes(found))
                });
                if taken && manifest.direct() {
                    return self.passed_tree(input, manifest).await;
                }
                let snapshot = self.remote_tree(&input.source, &manifest).await?;
                (
                    FileKind::Directory,
                    self.directory(&snapshot).await?.0,
                    local(snapshot),
                )
            }
            None if input.source.contains("://") => {
                if let Some(passed) = self.passed(input).await? {
                    return Ok(passed);
                }
                let copy = match self.remote(&input.source).await {
                    // The lookup before the read said what the workflow leaves open.
                    Err(error)
                        if input.kind_unstated
                            && !error.retryable()
                            && self.settings.storage.known_directory(&input.source) =>
                    {
                        let mut folder = input.clone();
                        folder.directory = true;
                        return Box::pin(self.input(&folder, siblings)).await;
                    }
                    copy => copy?,
                };
                let snapshot = self.private(&copy, false, siblings).await?;
                executable |= input.writable != Writable::Copy
                    && tokio::fs::metadata(&snapshot).await?.permissions().mode() & 0o111 != 0;
                (
                    FileKind::File,
                    self.file(&snapshot).await?.0,
                    local(snapshot),
                )
            }
            // A directory that the workflow makes itself, like an empty CWL `Directory` literal.
            None if input.directory && input.source.is_empty() => (
                FileKind::Directory,
                self.tree(&Tree::default()).await?,
                Source::Stored,
            ),
            None if !source.exists() => return Err(RunnerError::Missing(source.to_owned())),
            None if input.directory || source.is_dir() => {
                let snapshot = self.private(source, true, siblings).await?;
                (
                    FileKind::Directory,
                    self.directory(&snapshot).await?.0,
                    local(snapshot),
                )
            }
            None => {
                let snapshot = self.private(source, false, siblings).await?;
                executable |= input.writable != Writable::Copy
                    && tokio::fs::metadata(&snapshot).await?.permissions().mode() & 0o111 != 0;
                (
                    FileKind::File,
                    self.file(&snapshot).await?.0,
                    local(snapshot),
                )
            }
        };
        let file = InputFile {
            path: input.path.clone(),
            kind,
            digest,
            executable,
            writable: input.writable == Writable::Copy,
        };
        Ok((file, from))
    }
}

impl Inputs<'_> {
    /// A remote file that stays where it lies: known by the verified digest of its provider,
    /// with its direct reference. `None` when the backend fetches nothing itself, or the
    /// provider knows no digest or reference of the file.
    async fn passed(&self, input: &Input) -> Result<Option<(InputFile, Source)>, RunnerError> {
        if matches!(self.direct, Direct::Never) {
            return Ok(None);
        }
        let Some(details) = self.settings.storage.describe(&input.source).await? else {
            return Ok(None);
        };
        let (Some(digest), Some(reference)) = (details.verified(), details.direct.clone()) else {
            return Ok(None);
        };
        if !self.direct.takes(&reference) {
            return Ok(None);
        }
        let digest = sha256(digest, &input.source)?;
        if self.mode == Mode::Run {
            let version = details.metadata.version.clone();
            let size = details.metadata.size;
            (self.settings.storage).note_direct(&input.source, digest.as_str(), size, version);
        }
        let file = InputFile {
            path: input.path.clone(),
            kind: FileKind::File,
            digest: digest.clone(),
            executable: input.executable,
            writable: input.writable == Writable::Copy,
        };
        let passed = Passed {
            relative: String::new(),
            source: input.source.clone(),
            digest,
            size: details.metadata.size,
            executable: input.executable,
            reference,
            endpoints: details.endpoints,
        };
        let (files, empty) = (vec![passed], Vec::new());
        Ok(Some((file, Source::Direct { files, empty })))
    }

    /// A remote directory that stays where it lies, as each of its files has a verified digest
    /// and a direct reference: its tree goes into the store, and its files to the workers.
    async fn passed_tree(
        &self,
        input: &Input,
        manifest: storage::TreeManifest,
    ) -> Result<(InputFile, Source), RunnerError> {
        let (mut entries, mut files) = (Vec::new(), Vec::new());
        let base = input.source.trim_end_matches('/');
        for file in manifest.files {
            inside_tree(&file.path, &input.source)?;
            let digest = sha256(file.digest.as_deref().unwrap_or_default(), &input.source)?;
            entries.push(TreeEntry::File {
                path: file.path.clone(),
                digest: digest.clone(),
                size: file.size,
                executable: file.executable,
            });
            let reference = file
                .direct
                .ok_or_else(|| RunnerError::Tree(input.source.clone()))?;
            let source = format!("{base}/{}", file.path);
            if self.mode == Mode::Run {
                (self.settings.storage).note_direct(&source, digest.as_str(), file.size, None);
            }
            files.push(Passed {
                source,
                relative: file.path,
                digest,
                size: file.size,
                executable: file.executable,
                endpoints: reference.endpoint.iter().cloned().collect(),
                reference,
            });
        }
        for path in &manifest.empty {
            inside_tree(path, &input.source)?;
            entries.push(TreeEntry::EmptyDirectory { path: path.clone() });
        }
        let file = InputFile {
            path: input.path.clone(),
            kind: FileKind::Directory,
            digest: self.tree(&Tree { entries }).await?,
            executable: false,
            writable: input.writable == Writable::Copy,
        };
        let empty = manifest.empty;
        Ok((file, Source::Direct { files, empty }))
    }

    /// A private copy of a remote directory with the files of `manifest`, each fetched into the
    /// downloads once. A lookup of the cache downloads nothing, so it cannot know the directory.
    async fn remote_tree(
        &self,
        source: &str,
        manifest: &storage::TreeManifest,
    ) -> Result<PathBuf, RunnerError> {
        if self.mode == Mode::Look {
            return Err(RunnerError::NotDownloaded(source.to_owned()));
        }
        let storage = &self.settings.storage;
        let folder = self.snapshots.folder().await?.join("input");
        tokio::fs::create_dir(&folder).await?;
        let base = source.trim_end_matches('/');
        for file in &manifest.files {
            inside_tree(&file.path, source)?;
            let address = format!("{base}/{}", file.path);
            let copy = storage.fetch(&address, &self.settings.downloads).await?;
            let target = folder.join(&file.path);
            tokio::fs::create_dir_all(target.parent().expect("a parent")).await?;
            tokio::fs::copy(&copy, &target).await?;
            let mode = if file.executable { 0o755 } else { 0o644 };
            tokio::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).await?;
        }
        for path in &manifest.empty {
            inside_tree(path, source)?;
            tokio::fs::create_dir_all(folder.join(path)).await?;
        }
        readable_snapshot(folder.parent().expect("a snapshot parent")).await?;
        Ok(tokio::fs::canonicalize(folder).await?)
    }

    /// A declared input that lies in a folder that the task sees in place: hashed where it
    /// is for the cache key, and staged by nothing.
    pub(crate) async fn present(&self, input: &Input) -> Result<(InputFile, Source), RunnerError> {
        let path = Path::new(&input.source);
        let metadata = tokio::fs::metadata(path).await.map_err(|error| {
            std::io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        })?;
        let (kind, digest) = match metadata.is_dir() {
            true => (FileKind::Directory, self.directory(path).await?.0),
            false => (FileKind::File, self.file(path).await?.0),
        };
        let file = InputFile {
            path: input.path.clone(),
            kind,
            digest,
            executable: metadata.permissions().mode() & 0o111 != 0 && kind == FileKind::File,
            writable: false,
        };
        Ok((file, Source::Present))
    }
}

/// The digest of a remote file from the hexadecimal SHA-256 that its provider verified.
fn sha256(hex: &str, source: &str) -> Result<Digest, RunnerError> {
    let invalid = |_| RunnerError::Tree(source.to_owned());
    format!("sha256:{hex}").parse().map_err(invalid)
}

/// Refuses a path of a remote directory that would leave the directory.
fn inside_tree(path: &str, source: &str) -> Result<(), RunnerError> {
    let parts: Vec<&str> = path.split('/').collect();
    let plain = (parts.iter()).all(|part| !part.is_empty() && *part != "." && *part != "..");
    match plain && !path.chars().any(char::is_control) {
        true => Ok(()),
        false => Err(RunnerError::Tree(source.to_owned())),
    }
}

/// Checks the paths of a remote directory before anything of it is staged: each stays in the
/// directory, none comes twice, and no file or empty directory holds another path.
fn checked_tree(manifest: &storage::TreeManifest, source: &str) -> Result<(), RunnerError> {
    let paths = (manifest.files.iter().map(|file| file.path.as_str()))
        .chain(manifest.empty.iter().map(String::as_str));
    let mut seen = std::collections::BTreeSet::new();
    for path in paths {
        inside_tree(path, source)?;
        if !seen.insert(path) {
            return Err(RunnerError::Tree(source.to_owned()));
        }
    }
    for path in &seen {
        let mut ancestor = *path;
        while let Some((parent, _)) = ancestor.rsplit_once('/') {
            if seen.contains(parent) {
                return Err(RunnerError::Tree(source.to_owned()));
            }
            ancestor = parent;
        }
    }
    Ok(())
}

/// Whether an input already lies, as itself, in a folder that the task sees in place.
pub(crate) fn present(input: &Input, folders: &[PathBuf], workdir: Option<&str>) -> bool {
    if input.writable != Writable::No
        || input.content.is_some()
        || input.source.is_empty()
        || input.source.contains("://")
    {
        return false;
    }
    let target = match (Path::new(&input.path).is_absolute(), workdir) {
        (true, _) => PathBuf::from(&input.path),
        (false, Some(workdir)) => Path::new(workdir).join(&input.path),
        (false, None) => return false,
    };
    match (
        std::fs::canonicalize(&input.source),
        std::fs::canonicalize(&target),
    ) {
        (Ok(source), Ok(target)) => {
            source == target && folders.iter().any(|folder| target.starts_with(folder))
        }
        _ => false,
    }
}

/// Makes only private copies readable through container mounts, without following links.
pub(crate) async fn readable_snapshot(root: &Path) -> Result<(), RunnerError> {
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        tokio::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).await?;
        let mut entries = tokio::fs::read_dir(&directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let kind = entry.file_type().await?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                let executable = entry.metadata().await?.permissions().mode() & 0o111 != 0;
                let mode = if executable { 0o755 } else { 0o644 };
                tokio::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(mode))
                    .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_tree_conflicts() {
        let tree = |files: &[&str], empty: &[&str]| storage::TreeManifest {
            files: (files.iter())
                .map(|path| storage::TreeFile {
                    path: (*path).to_owned(),
                    size: 1,
                    digest: None,
                    executable: false,
                    direct: None,
                })
                .collect(),
            empty: empty.iter().map(|path| (*path).to_owned()).collect(),
        };
        let source = "aruna://project/tree";
        assert!(checked_tree(&tree(&["a/b", "a/c", "d"], &["e/f"]), source).is_ok());
        for (files, empty) in [
            (&["a", "a"][..], &[][..]),
            (&["a", "a/b"], &[]),
            (&["a/b"], &["a"]),
            (&["x"], &["x"]),
            (&["a\nb"], &[]),
            (&["../a"], &[]),
        ] {
            let checked = checked_tree(&tree(files, empty), source);
            assert!(checked.is_err(), "{files:?} {empty:?}");
        }
    }

    #[tokio::test]
    async fn imported_references_local() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("reference");
        std::fs::write(&source, b"reference").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o444)).unwrap();
        let digest = Digest::sha256(b"reference");
        let mut references = crate::References::default();
        references.register(&source, digest.clone()).await.unwrap();
        let store = Store::local(&root.path().join("store")).unwrap();
        let settings = Settings {
            downloads: root.path().join("downloads"),
            import_inputs: true,
            storage: storage::Storage::default(),
            digests: None,
        };
        let inputs = Inputs {
            store: &store,
            settings: &settings,
            references: &references,
            mode: Mode::Run,
            snapshots: Snapshots::new(&settings, "test"),
            direct: Direct::Never,
            tenant: "",
        };
        for named in [
            source.to_string_lossy().into_owned(),
            format!("file://{}", source.display()),
        ] {
            let (file, from) = inputs
                .input(
                    &Input {
                        path: "reference".into(),
                        source: named,
                        ..Input::default()
                    },
                    &BTreeMap::new(),
                )
                .await
                .unwrap();
            assert_eq!(file.digest, digest);
            assert!(matches!(from, Source::Local(path) if path == source));
        }
        assert!(!store.has_content(&digest).await.unwrap());
        assert!(!settings.downloads.join("input-snapshots").exists());
    }
}
