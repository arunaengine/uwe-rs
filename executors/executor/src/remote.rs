//! Prepares an attempt for a node that shares no folders with this machine: uploads its inputs
//! to the staging root, writes the plan of the helper, and collects what the attempt sent back.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use content_store::{Store, hash_file, layout};
use task_model::Digest;

use crate::binary::Binary;
use crate::helper::{Discovery, Input, Plan, Record, Request};
use crate::job::{CONTROL, DirectSource, ExecutorError, Finished, HOME, Job, MOUNTS, WORK};
use crate::multipart::Multipart;
use crate::process::Mount;

/// The staging root of a backend whose nodes share no folders with this machine.
#[derive(Clone, Debug)]
pub struct RemoteStage {
    /// The staging root, like `s3://bucket/prefix`, which this machine and the nodes reach.
    pub objects: Store,
    /// How long the presigned requests of a plan work. It must cover the time that an attempt
    /// waits in the queue and the time that it runs.
    pub expiry: Duration,
    /// How many output files an attempt may send back.
    pub max_outputs: usize,
    /// Whether the nodes reach the staging root with credentials of their own, which the helper
    /// gets from [`crate::helper::STORAGE`], instead of with presigned requests.
    pub credentials: bool,
    /// Whether [`RemoteStage::clean`] removes the objects of an attempt after its collection.
    pub cleanup: bool,
    /// How presigned plans send output files above the size of one upload; `None` refuses them.
    pub multipart: Option<Multipart>,
}

/// The inputs of an attempt in the staging root, by their paths in the folder of the attempt.
#[derive(Debug, Default)]
pub struct Layout {
    pub files: Vec<Placed>,
    pub directories: Vec<String>,
    /// What the container sees besides the folder of the attempt: the inputs at absolute paths.
    pub mounts: Vec<Mount>,
    /// The inputs that the node fetches where they lie, by their paths in the folder.
    pub direct: Vec<DirectSource>,
}

/// One input file, whose content is at `cas/...` in the staging root.
#[derive(Debug)]
pub struct Placed {
    pub path: String,
    pub digest: Digest,
    pub size: u64,
    pub executable: bool,
}

/// A plan in the staging root, and the mounts that the container needs.
#[derive(Debug)]
pub struct Planned {
    /// Where the attempt sends its outputs back, below the staging root.
    pub prefix: String,
    /// Where the node reads the plan: a presigned URL or a `file://` URL.
    pub location: String,
    /// Where the plan is in the staging root, in `cas/`.
    pub plan: String,
    pub mounts: Vec<Mount>,
}

impl RemoteStage {
    /// Uploads the inputs of `job`, the `extra` texts, like the wrapper, and the local `files`
    /// as the folder `root` of the attempt shows them, and writes the plan that sends back
    /// `records`. An `open` plan lets every user change what stage-in makes.
    pub async fn plan(
        &self,
        job: Job<'_>,
        root: &Path,
        extra: &[(&str, String)],
        files: &[(&str, &Path)],
        records: &[&str],
        open: bool,
    ) -> Result<Planned, ExecutorError> {
        self.plan_discovery(
            job,
            root,
            extra,
            files,
            records,
            open,
            Discovery::of(job.spec, job.staging),
            false,
        )
        .await
    }

    /// Keeps discovery metadata independent of reference inputs omitted from the upload. A
    /// helper `within` the container of the task places inputs where the task looks for them.
    #[expect(
        clippy::too_many_arguments,
        reason = "Discovery retains original input aliases when the upload job omits references."
    )]
    pub async fn plan_discovery(
        &self,
        job: Job<'_>,
        root: &Path,
        extra: &[(&str, String)],
        files: &[(&str, &Path)],
        records: &[&str],
        open: bool,
        mut discovery: Option<Discovery>,
        within: bool,
    ) -> Result<Planned, ExecutorError> {
        // Such an output, like a volume at `/tmp`, would hold a copy of itself.
        let base = Path::new(job.spec.workdir.as_deref().unwrap_or(WORK));
        let holds =
            |rule: &&task_model::OutputRule| within && root.starts_with(base.join(&rule.pattern));
        if let Some(rule) = job.spec.outputs.iter().find(holds) {
            return Err(ExecutorError::Unsupported(format!(
                "the output {} holds the folder of the task, {}; set another task_folder",
                rule.pattern,
                root.display()
            )));
        }
        let prefix = crate::capture::attempt_prefix(job)?;
        let layout = self.upload(job, root, extra, files).await?;
        let own = || root.join(WORK).to_string_lossy().into_owned();
        // A task that runs as Kubernetes runs it only starts in the folder that it names.
        let named = (job.spec.workdir.clone()).filter(|_| job.spec.run_as.is_none());
        let work = named
            .or_else(|| (!layout.mounts.is_empty()).then(own))
            .filter(|_| within);
        if let Some(discovery) = &mut discovery {
            discovery.work = work.clone();
        }
        let mut plan = Plan {
            directories: layout.directories,
            open,
            // The work folder of an image may be read-only, and stays as it is without inputs.
            work: work.filter(|_| outside(job).next().is_some()),
            // A relative folder is in the work folder that the task names, if it names one.
            hidden: (job.spec.inputs.iter())
                .filter(|input| input.kind == task_model::FileKind::Directory)
                .map(|input| &input.path)
                .chain(&job.placement.mounts)
                .map(|path| base.join(path))
                .filter(|place| within && place.is_absolute())
                .map(|place| place.to_string_lossy().into_owned())
                .collect(),
            discovery,
            ..Plan::default()
        };
        for file in layout.files {
            plan.inputs.push(Input {
                request: self.request(&layout::content(&file.digest), false).await?,
                path: file.path,
                sha256: file.digest.hex().to_owned(),
                size: file.size,
                executable: file.executable,
            });
        }
        // The helper checks the digest of what it reads from the source itself.
        for file in layout.direct {
            plan.inputs.push(Input {
                request: Request {
                    method: "GET".into(),
                    url: file.reference.url,
                    headers: file.reference.headers,
                },
                path: file.path,
                sha256: file.digest.hex().to_owned(),
                size: file.size,
                executable: file.executable,
            });
        }
        if let Some(multipart) = self.multipart.as_ref().filter(|_| !self.credentials) {
            plan.large = multipart.begin(&prefix, self.expiry).await?;
            plan.threshold = Some(multipart.threshold);
            plan.least_part = Some(multipart.least_part);
            let location = format!("{prefix}/control/{}", crate::capture::LARGE);
            plan.records.push(Record {
                name: crate::capture::LARGE.into(),
                request: self.request(&location, true).await?,
            });
        }
        for number in 1..=self.max_outputs {
            let location = format!("{prefix}/files/{number}");
            plan.files.push(self.request(&location, true).await?);
        }
        for name in records {
            let location = format!("{prefix}/control/{name}");
            plan.records.push(Record {
                name: (*name).to_owned(),
                request: self.request(&location, true).await?,
            });
        }
        let text = serde_json::to_vec(&plan).map_err(failed)?;
        let digest = self
            .objects
            .put_content(text.into())
            .await
            .map_err(failed)?;
        let plan = layout::content(&digest);
        let location = self.request(&plan, false).await?.url;
        Ok(Planned {
            prefix,
            location,
            plan,
            mounts: layout.mounts,
        })
    }

    /// Uploads the input files of `job`, the `extra` texts and the local `files` to `cas/...`
    /// in the staging root, where they are not yet, and lays them out as `place` does with
    /// copies. The paths of `extra` and `files` are in the folder of the attempt.
    pub async fn upload(
        &self,
        job: Job<'_>,
        root: &Path,
        extra: &[(&str, String)],
        files: &[(&str, &Path)],
    ) -> Result<Layout, ExecutorError> {
        let staging = job.staging;
        let mut layout = Layout {
            directories: vec![WORK.into(), CONTROL.into(), HOME.into()],
            ..Layout::default()
        };
        let mut absolute = BTreeSet::new();
        let mut pending = Vec::new();
        for input in &staging.inputs {
            if input.in_place {
                return Err(ExecutorError::Unsupported(
                    "object-store staging cannot change an input in place".into(),
                ));
            }
            let folder = folder_path(&input.path)?;
            if input.path.starts_with('/') {
                absolute.insert(input.path.trim_end_matches('/').to_owned());
            }
            pending.push((input.source.clone(), folder, input.executable));
        }
        for directory in &staging.directories {
            layout.directories.push(folder_path(directory)?);
            if directory.starts_with('/') {
                absolute.insert(directory.trim_end_matches('/').to_owned());
            }
        }
        if let Some(stdin) = &staging.stdin {
            pending.push((stdin.clone(), format!("{CONTROL}/stdin"), false));
        }
        for direct in &staging.direct {
            if direct.path.starts_with('/') {
                absolute.insert(direct.path.trim_end_matches('/').to_owned());
            }
            layout.direct.push(DirectSource {
                path: folder_path(&direct.path)?,
                ..direct.clone()
            });
        }
        for (path, file) in files {
            let (digest, size) = remembered(file).await?;
            if !self.objects.has_content(&digest).await.map_err(failed)? {
                (self.objects.put_file_as(file, &digest))
                    .await
                    .map_err(failed)?;
            }
            layout.files.push(Placed {
                path: (*path).to_owned(),
                digest,
                size,
                executable: false,
            });
        }
        while let Some((source, path, executable)) = pending.pop() {
            let metadata = std::fs::metadata(&source).map_err(|_| {
                ExecutorError::Unsupported(format!(
                    "object-store staging cannot place {}, which is a link to nothing",
                    source.display()
                ))
            })?;
            if metadata.is_dir() {
                if std::fs::symlink_metadata(&source)?.is_symlink() {
                    return Err(ExecutorError::Unsupported(
                        "object-store staging cannot place a link to a directory".into(),
                    ));
                }
                let mut empty = true;
                for entry in std::fs::read_dir(&source)? {
                    let entry = entry?;
                    let name = entry.file_name().into_string().map_err(|_| {
                        ExecutorError::Unsupported("object-store paths must be UTF-8".into())
                    })?;
                    let mode = std::fs::metadata(entry.path()).map(|data| data.permissions());
                    let runs = mode.is_ok_and(|mode| mode.mode() & 0o111 != 0);
                    pending.push((entry.path(), format!("{path}/{name}"), runs));
                    empty = false;
                }
                if empty {
                    layout.directories.push(path);
                }
                continue;
            }
            let (digest, size) = hash_file(&source).await.map_err(failed)?;
            if !self.objects.has_content(&digest).await.map_err(failed)? {
                self.objects
                    .put_file_as(&source, &digest)
                    .await
                    .map_err(failed)?;
            }
            layout.files.push(Placed {
                path,
                digest,
                size,
                executable,
            });
        }
        for (path, text) in extra {
            let size = text.len() as u64;
            let digest = (self
                .objects
                .put_content(text.clone().into_bytes().into())
                .await)
                .map_err(failed)?;
            layout.files.push(Placed {
                path: (*path).to_owned(),
                digest,
                size,
                executable: false,
            });
        }
        let mut outer: Vec<String> = Vec::new();
        // In sorted order a folder comes right before the folders inside it.
        for path in absolute {
            if !outer
                .iter()
                .any(|folder| Path::new(&path).starts_with(folder))
            {
                outer.push(path);
            }
        }
        layout.mounts = (outer.into_iter())
            .map(|path| Mount {
                source: root.join(MOUNTS).join(path.trim_start_matches('/')),
                target: path,
                read_only: false,
            })
            .collect();
        Ok(layout)
    }

    /// Downloads what an attempt sent back to `prefix` into its folder `root`: the `records` in
    /// the control folder, and after a success its outputs where the wrapper found them.
    pub async fn collect(
        &self,
        prefix: &str,
        root: &Path,
        records: &[&str],
    ) -> Result<(), ExecutorError> {
        tokio::fs::create_dir_all(root.join(CONTROL)).await?;
        let objects = self.objects.objects(&format!("{prefix}/")).await;
        for object in objects.map_err(failed)? {
            let relative = object.location.strip_prefix(&format!("{prefix}/"));
            let Some(target) =
                relative.and_then(|relative| crate::capture::target(root, relative, records))
            else {
                continue;
            };
            (self
                .objects
                .read_object(&object.location, None, &target, None))
            .await
            .map_err(failed)?;
        }
        // An output that went up in parts lies at its slot, which the map of the helper names.
        let map = root.join(CONTROL).join(crate::capture::LARGE);
        if let Ok(text) = tokio::fs::read_to_string(&map).await {
            for line in text.lines() {
                let digits =
                    |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
                let (number, slot) = (line.split_once(' '))
                    .filter(|(number, slot)| digits(number) && digits(slot))
                    .ok_or_else(|| failed("the map of large outputs is invalid"))?;
                let target = crate::capture::target(root, &format!("files/{number}"), records);
                let target = target.ok_or_else(|| failed("a large output has no place"))?;
                let location = format!("{prefix}/large/{slot}");
                (self.objects.read_object(&location, None, &target, None))
                    .await
                    .map_err(failed)?;
            }
        }
        let finished = Finished::from_control(root.to_owned())?;
        if finished.exit_code == Some(0) {
            crate::capture::arrange(&finished).await?;
        }
        Ok(())
    }

    /// Removes what an attempt sent back to `prefix` and its plan at `plan`, when the stage
    /// cleans up. The inputs in `cas/` stay, as other attempts may use them. A failure only
    /// leaves objects behind, so it is a warning.
    pub async fn clean(&self, prefix: &str, plan: &str) {
        if let Err(error) = self.try_clean(prefix, plan).await {
            tracing::warn!(prefix, %error, "cannot remove the objects of an attempt");
        }
    }

    /// Removes attempt objects, preserving a caller's durable cleanup obligation on failure.
    /// The multipart uploads of its plan that a helper left unfinished, as when it died, go
    /// too; one that is complete stays.
    pub async fn try_clean(&self, prefix: &str, plan: &str) -> Result<(), ExecutorError> {
        if let Ok(bytes) = self.objects.get_object(plan).await
            && let Ok(planned) = serde_json::from_slice::<crate::helper::Plan>(&bytes)
        {
            crate::multipart::abort(&planned.large).await;
        }
        if !self.cleanup {
            return Ok(());
        }
        let objects = self
            .objects
            .objects(&format!("{prefix}/"))
            .await
            .map_err(failed)?;
        let mut locations: Vec<String> =
            objects.into_iter().map(|object| object.location).collect();
        locations.push(plan.to_owned());
        for location in locations {
            self.objects.remove(&location).await.map_err(failed)?;
        }
        Ok(())
    }

    /// Downloads one record of an attempt into the control folder of `root`, if it is there.
    pub async fn fetch(
        &self,
        prefix: &str,
        name: &str,
        root: &Path,
    ) -> Result<bool, ExecutorError> {
        let location = format!("{prefix}/control/{name}");
        let target = root.join(CONTROL).join(name);
        match self
            .objects
            .read_object(&location, None, &target, None)
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if error.missing() => Ok(false),
            Err(error) => Err(failed(error)),
        }
    }

    /// Where a job downloads `binary` with `curl` or `wget`: a presigned URL, or a `file://` URL
    /// for a staging root in a folder. The first call uploads the binary, where it is not yet.
    pub async fn binary(&self, binary: &Binary) -> Result<String, ExecutorError> {
        if !binary.uploaded.load(Ordering::Relaxed) {
            if !self
                .objects
                .has_content(&binary.digest)
                .await
                .map_err(failed)?
            {
                (self.objects.put_file_as(&binary.file, &binary.digest))
                    .await
                    .map_err(failed)?;
            }
            binary.uploaded.store(true, Ordering::Relaxed);
        }
        // The job has no helper yet to read an object address with credentials.
        let stage = RemoteStage {
            credentials: false,
            ..self.clone()
        };
        Ok(stage
            .request(&layout::content(&binary.digest), false)
            .await?
            .url)
    }

    /// A presigned upload, or a `file://` URL, of the record `name` of the attempt at `prefix`,
    /// which a job sends without the helper, like its log when the helper cannot run.
    pub async fn record(&self, prefix: &str, name: &str) -> Result<Request, ExecutorError> {
        let stage = RemoteStage {
            credentials: false,
            ..self.clone()
        };
        stage
            .request(&format!("{prefix}/control/{name}"), true)
            .await
    }

    /// Persists a small control record before a node performs its corresponding effect.
    pub async fn write_record(
        &self,
        prefix: &str,
        name: &str,
        bytes: &[u8],
    ) -> Result<(), ExecutorError> {
        let request = self.record(prefix, name).await?;
        let url = reqwest::Url::parse(&request.url).map_err(failed)?;
        if url.scheme() == "file" {
            let path = url
                .to_file_path()
                .map_err(|()| failed("invalid local record URL"))?;
            let parent = path
                .parent()
                .ok_or_else(|| failed("record has no parent"))?;
            tokio::fs::create_dir_all(parent).await?;
            let mut file = tokio::fs::File::create(&path).await?;
            use tokio::io::AsyncWriteExt;
            file.write_all(bytes).await?;
            file.sync_all().await?;
            std::fs::File::open(parent)?.sync_all()?;
            return Ok(());
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(failed)?;
        let mut upload = client.put(url).body(bytes.to_vec());
        for (name, value) in request.headers {
            upload = upload.header(name, value);
        }
        upload
            .send()
            .await
            .map_err(failed)?
            .error_for_status()
            .map_err(failed)?;
        Ok(())
    }

    /// A request that reads or writes `location`: presigned, the address of the object for
    /// nodes with credentials, or a `file://` URL for a staging root in a folder.
    async fn request(&self, location: &str, write: bool) -> Result<Request, ExecutorError> {
        let method = if write { "PUT" } else { "GET" };
        if let Some(path) = self.objects.local_path(location) {
            let url = reqwest::Url::from_file_path(&path)
                .map_err(|()| failed(format!("{} is not an absolute path", path.display())))?;
            return Ok(Request {
                method: method.into(),
                url: url.into(),
                headers: Vec::new(),
            });
        }
        if self.credentials {
            return Ok(Request {
                method: method.into(),
                url: self.objects.url(location),
                headers: Vec::new(),
            });
        }
        let signed = match write {
            true => self.objects.presign_write(location, self.expiry).await,
            false => self.objects.presign_read(location, self.expiry).await,
        };
        let signed = signed.map_err(failed)?;
        Ok(Request {
            method: signed.method,
            url: signed.url,
            headers: signed.headers,
        })
    }
}

/// Where a helper in the container of a task places things outside the folder of the attempt:
/// at absolute paths, and in the work folder that the task names.
pub fn outside(job: Job<'_>) -> impl Iterator<Item = PathBuf> {
    // A task that runs as Kubernetes runs it only starts in the folder that it names.
    let named = (job.spec.workdir.as_deref()).filter(|_| job.spec.run_as.is_none());
    (job.staging.inputs.iter().map(|input| &input.path))
        .chain(&job.staging.directories)
        .chain(job.staging.direct.iter().map(|direct| &direct.path))
        .filter(move |path| named.is_some() || path.starts_with('/'))
        .map(move |path| Path::new(named.unwrap_or_default()).join(path))
}

/// The digest and size of a local file that attempts stage again and again, like an image
/// archive: hashed once while its size and time of change stay the same.
async fn remembered(file: &Path) -> Result<(Digest, u64), ExecutorError> {
    type Known = std::collections::BTreeMap<std::path::PathBuf, (u64, SystemTime, Digest)>;
    static KNOWN: std::sync::Mutex<Known> = std::sync::Mutex::new(Known::new());
    let known = || KNOWN.lock().unwrap_or_else(|poison| poison.into_inner());
    let metadata = tokio::fs::metadata(file).await?;
    let (size, modified) = (metadata.len(), metadata.modified()?);
    let same = |(was, then, _): &&(u64, SystemTime, Digest)| *was == size && *then == modified;
    if let Some((_, _, digest)) = known().get(file).filter(same) {
        return Ok((digest.clone(), size));
    }
    let (digest, hashed) = hash_file(file).await.map_err(failed)?;
    known().insert(file.to_owned(), (hashed, modified, digest.clone()));
    Ok((digest, hashed))
}

/// The path of an input in the folder of an attempt: in the work directory, or below `mounts`
/// for an absolute path.
fn folder_path(path: &str) -> Result<String, ExecutorError> {
    let parts: Vec<&str> = (path.split('/'))
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() || parts.contains(&"..") || path.contains('\0') {
        return Err(ExecutorError::Unsupported(format!(
            "the input path {path:?} leaves its folder"
        )));
    }
    let base = if path.starts_with('/') { MOUNTS } else { WORK };
    Ok(format!("{base}/{}", parts.join("/")))
}

/// How often the results of an attempt are collected before it fails.
const COLLECT_TRIES: u32 = 4;

/// Runs `collect` again after a growing pause while it fails, as a staging root fails for a
/// moment now and then and the results of a long task have no other copy.
pub async fn patiently<T, F, R>(mut collect: F) -> Result<T, ExecutorError>
where
    F: FnMut() -> R,
    R: std::future::Future<Output = Result<T, ExecutorError>>,
{
    let mut pause = Duration::from_secs(1);
    for _ in 1..COLLECT_TRIES {
        match collect().await {
            Err(error) if !matches!(error, ExecutorError::Cancelled) => {
                tracing::debug!(%error, "collecting the results again");
                tokio::time::sleep(pause).await;
                pause *= 2;
            }
            result => return result,
        }
    }
    collect().await
}

fn failed(error: impl std::fmt::Display) -> ExecutorError {
    std::io::Error::other(format!("object staging failed: {error}")).into()
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
