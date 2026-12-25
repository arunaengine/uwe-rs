//! What the container engine knows about images: their digests and default commands.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use bollard::auth::DockerCredentials;
use bollard::errors::Error as ApiError;
use bollard::models::ImageInspect;
use bollard::query_parameters::{CreateImageOptions, PushImageOptions};
use futures_util::StreamExt;
use tracing::instrument::WithSubscriber;

use crate::credentials::Credential;

use crate::engine::ContainerEngine;
use crate::job::ExecutorError;

/// The engine operation that creates a locally available image from an archive.
#[derive(Clone, Copy, Debug)]
pub enum ImageSource {
    Build,
    Load,
    Import,
}

impl ContainerEngine {
    /// Prepares an image under a content-addressed tag and returns its immutable engine ID.
    pub async fn prepare_image(
        &self,
        source: ImageSource,
        archive: &std::path::Path,
        tag: &str,
        expected: Option<&str>,
        cancel: &crate::CancellationToken,
    ) -> Result<String, ExecutorError> {
        tokio::select! {
            () = cancel.cancelled() => Err(ExecutorError::Cancelled),
            result = tokio::time::timeout(std::time::Duration::from_secs(600), async {
                match inspect(self, tag).await {
                    Ok(image) => return image.id.ok_or_else(|| self.image_error("cached image has no ID")),
                    Err(ExecutorError::Engine { .. }) => {},
                    Err(error) => return Err(error),
                }
                let file = tokio::fs::File::open(archive).await?;
                let body = bollard::body_try_stream(tokio_util::io::ReaderStream::new(file));
                let mut loaded = Vec::new();
                match source {
                    ImageSource::Build => {
                        let options = bollard::query_parameters::BuildImageOptions {
                            t: Some(tag.to_owned()), rm: true, forcerm: true,
                            pull: Some("false".into()),
                            ..Default::default()
                        };
                        let mut stream = self.client().build_image(options, None, Some(body));
                        while let Some(step) = stream.next().await {
                            let step = step.map_err(|error| failed(self, error))?;
                            if let Some(error) = step.error_detail.and_then(|detail| detail.message) {
                                return Err(self.image_error(&error));
                            }
                        }
                    }
                    ImageSource::Load => {
                        let mut stream = self.client().import_image(
                            bollard::query_parameters::ImportImageOptions::default(), body, None);
                        while let Some(step) = stream.next().await {
                            let step = step.map_err(|error| failed(self, error))?;
                            if let Some(error) = step.error_detail.and_then(|detail| detail.message) {
                                return Err(self.image_error(&error));
                            }
                            if let Some(text) = step.stream {
                                for line in text.lines() {
                                    if let Some(image) = line.strip_prefix("Loaded image: ")
                                        .or_else(|| line.strip_prefix("Loaded image ID: ")) {
                                        loaded.push(image.to_owned());
                                    }
                                }
                            }
                        }
                    }
                    ImageSource::Import => {
                        let (repo, tag) = tag.rsplit_once(':').ok_or_else(|| self.image_error("image tag is missing"))?;
                        let options = CreateImageOptions {
                            from_src: Some("-".into()), repo: Some(repo.into()), tag: Some(tag.into()),
                            ..Default::default()
                        };
                        let mut stream = self.client().create_image(Some(options), Some(body), None);
                        while let Some(step) = stream.next().await {
                            let step = step.map_err(|error| failed(self, error))?;
                            if let Some(error) = step.error_detail.and_then(|detail| detail.message) {
                                return Err(self.image_error(&error));
                            }
                        }
                    }
                }
                let id = if matches!(source, ImageSource::Load) {
                    let mut identities = std::collections::BTreeSet::new();
                    for reference in loaded {
                        let image = inspect(self, &reference).await?;
                        identities.insert(image.id.ok_or_else(|| self.image_error("loaded image has no ID"))?);
                    }
                    let id = match expected {
                        Some(expected) => inspect(self, expected).await?.id
                            .ok_or_else(|| self.image_error("requested image has no ID"))?,
                        None if identities.len() == 1 => identities.first().unwrap().clone(),
                        None => return Err(self.image_error("dockerLoad needs dockerImageId for an archive with multiple images")),
                    };
                    if !identities.contains(&id) {
                        return Err(self.image_error("dockerLoad did not contain dockerImageId"));
                    }
                    self.tag_image(&id, tag).await?;
                    id
                } else {
                    inspect(self, tag).await?.id.ok_or_else(|| self.image_error("prepared image has no ID"))?
                };
                self.tag_image(&id, &format!("uwe-cwl:{}", id.trim_start_matches("sha256:"))).await?;
                Ok(id)
            }) => result.unwrap_or_else(|_| Err(self.image_error("image preparation exceeded 600 seconds"))),
        }
    }

    /// Builds a context archive into an image under `tag`, without network, unless the engine
    /// has it. Then it removes the other tags of the repository that `replaced` accepts, like
    /// those of older builds, unless a container uses them.
    pub async fn build_replacing(
        &self,
        context: &std::path::Path,
        tag: &str,
        replaced: impl Fn(&str) -> bool,
        cancel: &crate::CancellationToken,
    ) -> Result<(), ExecutorError> {
        if inspect(self, tag).await.is_ok() {
            return Ok(());
        }
        let build = async {
            let file = tokio::fs::File::open(context).await?;
            let body = bollard::body_try_stream(tokio_util::io::ReaderStream::new(file));
            let options = bollard::query_parameters::BuildImageOptions {
                t: Some(tag.to_owned()),
                rm: true,
                forcerm: true,
                pull: Some("false".into()),
                networkmode: Some("none".into()),
                ..Default::default()
            };
            let mut stream = self.client().build_image(options, None, Some(body));
            while let Some(step) = stream.next().await {
                let step = step.map_err(|error| failed(self, error))?;
                if let Some(error) = step.error_detail.and_then(|detail| detail.message) {
                    return Err(self.image_error(&error));
                }
            }
            Ok(())
        };
        tokio::select! {
            () = cancel.cancelled() => return Err(ExecutorError::Cancelled),
            result = tokio::time::timeout(std::time::Duration::from_secs(600), build) => {
                result.unwrap_or_else(|_| Err(self.image_error("the build exceeded 600 seconds")))?
            }
        }
        let Some((repository, _)) = tag.rsplit_once(':') else {
            return Ok(());
        };
        let options = bollard::query_parameters::ListImagesOptions {
            filters: Some(std::collections::HashMap::from([(
                "reference".into(),
                vec![repository.to_owned()],
            )])),
            ..Default::default()
        };
        let images = self.client().list_images(Some(options)).await;
        let older = (images.unwrap_or_default().into_iter())
            .flat_map(|image| image.repo_tags)
            .filter(|reference| reference != tag && replaced(reference));
        for reference in older {
            // An image in use stays; the engine refuses to remove it.
            let none: Option<bollard::query_parameters::RemoveImageOptions> = None;
            let _ = self.client().remove_image(&reference, none, None).await;
        }
        Ok(())
    }

    /// Pushes a local image to a repository like `host/team/image` under a tag of its ID, and
    /// gives the pushed reference by manifest digest, which remote executors pull.
    pub async fn push_image(
        &self,
        id: &str,
        repository: &str,
        cancel: &crate::CancellationToken,
    ) -> Result<String, ExecutorError> {
        let tag = id.trim_start_matches("sha256:").to_owned();
        self.tag_image(id, &format!("{repository}:{tag}")).await?;
        let parsed = crate::registry::Reference::parse(repository);
        let found = crate::credentials::lookup(&parsed.registry)
            .map_err(|error| self.image_error(&error))?;
        let hint = found.hint();
        let credentials = match &found.credential {
            Some(credential) => docker_credentials(&parsed.registry, credential),
            None if found.helper => return Err(self.image_error(hint)),
            None => DockerCredentials {
                serveraddress: Some(parsed.registry.clone()),
                ..Default::default()
            },
        };
        // Answers of the registry may hold secrets, so errors name none of their details.
        let rejected = || self.image_error(&format!("pushing to {repository} failed{hint}"));
        let push = async {
            let options = PushImageOptions {
                tag: Some(tag.clone()),
                ..Default::default()
            };
            let mut stream = self
                .client()
                .push_image(repository, Some(options), Some(credentials));
            while let Some(step) = stream.next().await {
                if step.map_or(true, |step| step.error_detail.is_some()) {
                    return Err(rejected());
                }
            }
            Ok(())
        };
        tokio::select! {
            () = cancel.cancelled() => return Err(ExecutorError::Cancelled),
            result = tokio::time::timeout(
                std::time::Duration::from_secs(600),
                push.with_subscriber(tracing::subscriber::NoSubscriber::default()),
            ) => result.unwrap_or_else(|_| Err(self.image_error("the push exceeded 600 seconds")))?,
        }
        let digests = inspect(self, id).await?.repo_digests.unwrap_or_default();
        let pushed = digests.iter().find_map(|reference| {
            let candidate = crate::registry::Reference::parse(reference);
            let same =
                candidate.registry == parsed.registry && candidate.repository == parsed.repository;
            same.then_some(candidate.digest).flatten()
        });
        pushed
            .map(|digest| format!("{repository}@{digest}"))
            .ok_or_else(|| self.image_error("the push gave no manifest digest"))
    }

    /// Saves a local image as a docker-archive tar at `file`, as `docker save` does, unless
    /// the file is there. It is written aside and moved, so no reader sees half of it.
    pub async fn save_image(
        &self,
        id: &str,
        file: &std::path::Path,
        cancel: &crate::CancellationToken,
    ) -> Result<(), ExecutorError> {
        if tokio::fs::try_exists(file).await? {
            return Ok(());
        }
        let folder = file.parent().unwrap_or(std::path::Path::new("."));
        tokio::fs::create_dir_all(folder).await?;
        let partial = tempfile::NamedTempFile::new_in(folder)?;
        let save = async {
            let mut output = tokio::fs::File::from_std(partial.reopen()?);
            let mut stream = self.client().export_image(id);
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|error| failed(self, error))?;
                tokio::io::AsyncWriteExt::write_all(&mut output, &chunk).await?;
            }
            output.sync_all().await?;
            Ok::<_, ExecutorError>(())
        };
        tokio::select! {
            () = cancel.cancelled() => return Err(ExecutorError::Cancelled),
            result = save => result?,
        }
        partial.persist(file).map_err(|error| error.error)?;
        Ok(())
    }

    async fn tag_image(&self, id: &str, reference: &str) -> Result<(), ExecutorError> {
        let (repo, tag) = reference
            .rsplit_once(':')
            .ok_or_else(|| self.image_error("image tag is missing"))?;
        self.client()
            .tag_image(
                id,
                Some(bollard::query_parameters::TagImageOptions {
                    repo: Some(repo.into()),
                    tag: Some(tag.into()),
                }),
            )
            .await
            .map_err(|error| failed(self, error))
    }

    fn image_error(&self, message: &str) -> ExecutorError {
        ExecutorError::Engine {
            engine: self.name.clone(),
            message: message.to_owned(),
        }
    }
}

/// The image pinned to its digest, like `debian@sha256:...`, pulling it first when it is not
/// local. `None` for an image without a registry digest, such as one built locally.
pub(crate) async fn pin(
    engine: &ContainerEngine,
    reference: &str,
) -> Result<Option<String>, ExecutorError> {
    let image = available(engine, reference).await?;
    if reference.contains("@sha256:") {
        return Ok(Some(reference.to_owned()));
    }
    Ok(pinned(reference, &image.repo_digests.unwrap_or_default()))
}

pub(crate) async fn available(
    engine: &ContainerEngine,
    reference: &str,
) -> Result<ImageInspect, ExecutorError> {
    available_for(engine, reference, None).await
}

pub(crate) async fn available_for(
    engine: &ContainerEngine,
    reference: &str,
    platform: Option<&str>,
) -> Result<ImageInspect, ExecutorError> {
    if let Ok(image) = inspect(engine, reference).await
        && platform.is_none_or(|platform| matches_platform(&image, platform))
    {
        return Ok(image);
    }
    let reference = match platform {
        Some(platform) => {
            crate::registry::resolve_for(reference, Some(platform))
                .await?
                .reference
        }
        None => reference.to_owned(),
    };
    pull(engine, &reference, platform).await?;
    let image = inspect(engine, &reference).await?;
    if let Some(platform) = platform
        && !matches_platform(&image, platform)
    {
        return Err(ExecutorError::Unsupported(format!(
            "the engine's image {reference} does not match {platform}"
        )));
    }
    Ok(image)
}

fn matches_platform(image: &ImageInspect, platform: &str) -> bool {
    let parts: Vec<&str> = platform.split('/').collect();
    (2..=3).contains(&parts.len())
        && image.os.as_deref() == Some(parts[0])
        && image.architecture.as_deref() == Some(parts[1])
        && (parts.len() == 2 || image.variant.as_deref() == Some(parts[2]))
}

async fn inspect(engine: &ContainerEngine, reference: &str) -> Result<ImageInspect, ExecutorError> {
    let client = engine.client();
    (client.inspect_image(reference).await).map_err(|error| failed(engine, error))
}

/// Pulls an image, as `docker pull` does.
async fn pull(
    engine: &ContainerEngine,
    reference: &str,
    platform: Option<&str>,
) -> Result<(), ExecutorError> {
    let parsed = crate::registry::Reference::parse(reference);
    let (found, lookup_error) = match crate::credentials::lookup(&parsed.registry) {
        Ok(found) => (found, None),
        Err(error) => (crate::credentials::Found::default(), Some(error)),
    };
    let credentials = found
        .credential
        .as_ref()
        .map(|credential| docker_credentials(&parsed.registry, credential));
    let options = CreateImageOptions {
        from_image: Some(tagged(reference)),
        platform: platform.unwrap_or_default().to_owned(),
        ..CreateImageOptions::default()
    };
    let explain =
        |message: String| match (&lookup_error, found.helper && found.credential.is_none()) {
            (Some(problem), _) => format!("{message}; {problem}"),
            (None, true) => format!("{message}{}", found.hint()),
            (None, false) => message,
        };
    let mut progress = engine
        .client()
        .create_image(Some(options), None, credentials);
    while let Some(step) = progress.next().await {
        let step = step.map_err(|error| {
            let text = error.to_string();
            if missing(&text) {
                return ExecutorError::MissingImage {
                    image: reference.to_owned(),
                    reason: explain(text),
                };
            }
            failed(engine, error)
        })?;
        if let Some(error) = step.error_detail.and_then(|detail| detail.message) {
            if missing(&error) {
                return Err(ExecutorError::MissingImage {
                    image: reference.to_owned(),
                    reason: explain(error),
                });
            }
            return Err(ExecutorError::Engine {
                engine: engine.name.clone(),
                message: format!("cannot pull {reference}: {error}"),
            });
        }
    }
    Ok(())
}

fn docker_credentials(registry: &str, credential: &Credential) -> DockerCredentials {
    let mut credentials = DockerCredentials {
        serveraddress: Some(registry.to_owned()),
        ..Default::default()
    };
    match credential {
        Credential::Basic(username, password) => {
            credentials.username = Some(username.clone());
            credentials.password = Some(password.clone());
        }
        Credential::Bearer(token) => credentials.registrytoken = Some(token.clone()),
        Credential::Identity(token) => credentials.identitytoken = Some(token.clone()),
    }
    credentials
}

/// The reference with `:latest` when it names no tag or digest, as `docker pull` does;
/// the Engine API would pull every tag of the repository instead.
fn tagged(reference: &str) -> String {
    let name = reference.rsplit('/').next().unwrap_or(reference);
    match name.contains([':', '@']) {
        true => reference.to_owned(),
        false => format!("{reference}:latest"),
    }
}

/// What a container of an image runs by default: its entrypoint and its command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Commands {
    entrypoint: Vec<String>,
    command: Vec<String>,
    /// The user that the image runs as, like `1000:100` or `nobody`; empty for root.
    pub(crate) user: String,
}

impl Commands {
    /// Asks the engine about an image.
    pub(crate) async fn of(
        engine: &ContainerEngine,
        reference: &str,
        platform: Option<&str>,
    ) -> Result<Commands, ExecutorError> {
        // An image that left the engine after the run pinned it, as by a prune, comes again.
        let image = available_for(engine, reference, platform).await?;
        let config = image.config.unwrap_or_default();
        Ok(Commands {
            entrypoint: config.entrypoint.unwrap_or_default(),
            command: config.cmd.unwrap_or_default(),
            user: config.user.unwrap_or_default(),
        })
    }

    /// What a container of the image runs for a task: its arguments through the entrypoint,
    /// as `docker run` runs them, or, for a task without arguments, the default command of
    /// the image, its entrypoint and then its command.
    pub(crate) fn arguments(
        &self,
        reference: &str,
        arguments: Vec<String>,
    ) -> Result<Vec<String>, ExecutorError> {
        let arguments = match arguments.is_empty() {
            true => self.command.clone(),
            false => arguments,
        };
        let command: Vec<String> = (self.entrypoint.iter().cloned()).chain(arguments).collect();
        if command.is_empty() {
            return Err(ExecutorError::NoCommand(reference.to_owned()));
        }
        Ok(command)
    }
}

/// The reference with the digest of its repository in the image's `RepoDigests`.
fn pinned(reference: &str, digests: &[String]) -> Option<String> {
    let parsed = crate::registry::Reference::parse(reference);
    let (_, hash) = digests
        .iter()
        .filter_map(|digest| digest.split_once('@'))
        .find(|(name, hash)| {
            let candidate = crate::registry::Reference::parse(name);
            hash.starts_with("sha256:")
                && candidate.registry == parsed.registry
                && candidate.repository == parsed.repository
        })?;
    Some(format!("{}@{hash}", parsed.name))
}

/// Whether the answer of a pull says that the registry has no such image, or does not let
/// this machine have it, rather than that the network failed. Docker and Podman give such
/// answers as text, like `manifest unknown` or `pull access denied`.
fn missing(answer: &str) -> bool {
    let answer = answer.to_lowercase();
    [
        "manifest unknown",
        "not found",
        "does not exist",
        "access denied",
        "unauthorized",
    ]
    .iter()
    .any(|words| answer.contains(words))
}

/// A request to the engine failed; another attempt may work.
pub(crate) fn failed(engine: &ContainerEngine, error: ApiError) -> ExecutorError {
    ExecutorError::Engine {
        engine: engine.name.clone(),
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_requested_platform() {
        let image = ImageInspect {
            os: Some("linux".into()),
            architecture: Some("arm".into()),
            variant: Some("v7".into()),
            ..ImageInspect::default()
        };
        assert!(matches_platform(&image, "linux/arm/v7"));
        assert!(matches_platform(&image, "linux/arm"));
        assert!(!matches_platform(&image, "linux/arm/v6"));
        assert!(!matches_platform(&image, "linux/amd64"));
        assert!(!matches_platform(&image, "arm"));
    }

    #[tokio::test]
    async fn pulls_pinned_reference() {
        use std::io::{BufRead, BufReader, Write};
        let folder = tempfile::tempdir().unwrap();
        let socket = folder.path().join("engine.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let mut pulled = false;
            for stream in listener.incoming().take(8) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                requests.push(path.clone());
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                let (status, body) = if path.contains("/images/create?") {
                    pulled = true;
                    ("200 OK", "{\"status\":\"pulled\"}\n")
                } else if path.contains("/images/") && !pulled {
                    ("404 Not Found", "{\"message\":\"missing\"}")
                } else if path.contains("/images/") {
                    (
                        "200 OK",
                        "{\"Id\":\"sha256:arm\",\"Os\":\"linux\",\"Architecture\":\"arm64\",\"RepoDigests\":[\"example/tool@sha256:ab\"],\"Config\":{\"Cmd\":[\"arm-command\"],\"User\":\"2000\"}}",
                    )
                } else {
                    ("200 OK", "{}")
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            requests
        });
        let engine = ContainerEngine::connect(socket.to_str().unwrap())
            .await
            .unwrap();
        let reference = "example/tool@sha256:ab";
        // A missing image is pulled before its default command is read.
        let pulled = Commands::of(&engine, reference, None).await.unwrap();
        assert_eq!(pulled.command, ["arm-command"]);
        assert_eq!(
            pin(&engine, reference).await.unwrap().as_deref(),
            Some(reference)
        );
        let commands = Commands::of(&engine, reference, Some("linux/arm64"))
            .await
            .unwrap();
        assert_eq!(commands.user, "2000");
        assert_eq!(commands.command, ["arm-command"]);
        pull(&engine, reference, Some("linux/arm64")).await.unwrap();
        let requests = server.join().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|path| path.contains("/images/create?"))
                .count(),
            2
        );
        assert!(
            requests[3].contains("example%2Ftool%40sha256%3Aab"),
            "{requests:?}"
        );
        assert!(
            requests[7].contains("platform=linux%2Farm64"),
            "{requests:?}"
        );
    }

    #[test]
    fn pulls_latest_tag() {
        assert_eq!(tagged("busybox"), "busybox:latest");
        assert_eq!(tagged("localhost:5000/tool"), "localhost:5000/tool:latest");
        assert_eq!(
            tagged("quay.io/biocontainers/fastqc:0.12"),
            "quay.io/biocontainers/fastqc:0.12"
        );
        assert_eq!(tagged("debian@sha256:ab"), "debian@sha256:ab");
    }

    #[test]
    fn avoids_missing_retries() {
        assert!(missing(
            "manifest for debian:nosuchtag not found: manifest unknown: manifest unknown"
        ));
        assert!(missing(
            "pull access denied for nosuchimage, repository does not exist or may require \
             'docker login'"
        ));
        assert!(!missing(
            "Get \"https://registry-1.docker.io/v2/\": dial tcp: lookup registry-1.docker.io: \
             i/o timeout"
        ));
    }

    #[test]
    fn uses_image_command() {
        let words =
            |words: &[&str]| -> Vec<String> { words.iter().map(|w| (*w).to_owned()).collect() };
        let commands = Commands {
            entrypoint: words(&["/entry.sh"]),
            command: words(&["serve"]),
            user: String::new(),
        };
        let given = commands
            .arguments("tool", words(&["-c", "x"]))
            .expect("a command");
        assert_eq!(given, ["/entry.sh", "-c", "x"]);
        let default = commands.arguments("tool", Vec::new()).expect("a command");
        assert_eq!(default, ["/entry.sh", "serve"]);
        let none = Commands::default()
            .arguments("tool", Vec::new())
            .unwrap_err();
        assert!(matches!(none, ExecutorError::NoCommand(_)), "{none}");
    }

    #[test]
    fn preserves_digest_repository() {
        let digests = [
            "localhost:5000/tool@sha256:cd".to_owned(),
            "docker.io/library/debian@sha256:ab".to_owned(),
        ];
        assert_eq!(
            pinned("debian:stable-slim", &digests).as_deref(),
            Some("debian@sha256:ab")
        );
        assert_eq!(
            pinned("localhost:5000/tool", &digests).as_deref(),
            Some("localhost:5000/tool@sha256:cd")
        );
        assert_eq!(
            pinned("localhost:5000/tool", &["x@sha256:cd".to_owned()]),
            None
        );
        assert_eq!(
            pinned("index.docker.io/debian:latest", &digests).as_deref(),
            Some("index.docker.io/debian@sha256:ab")
        );
        assert_eq!(pinned("built", &[]), None);
    }

    #[tokio::test]
    async fn pulls_with_credentials() {
        use std::io::{BufRead, BufReader, Write};
        let folder = tempfile::tempdir().unwrap();
        let socket = folder.path().join("engine.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let path = first
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let mut auth = None;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("x-registry-auth")
                    {
                        auth = Some(value.trim().to_owned());
                    }
                }
                let body = if path.contains("/images/create?") {
                    "{\"status\":\"pulled\"}\n"
                } else {
                    "{}"
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                if path.contains("/images/create?") {
                    return auth;
                }
            }
            None
        });
        let config = config_file::ConfigFile::parse(
            "[registry.\"private.example.org\"]\ntoken = \"configured\"\n",
            std::path::Path::new("config.toml"),
        )
        .unwrap();
        let registry = crate::credentials::Registry::from_config(&config)
            .unwrap()
            .without_files();
        let engine = ContainerEngine::connect(socket.to_str().unwrap())
            .await
            .unwrap();
        registry
            .scope(pull(&engine, "private.example.org/team/tool:1", None))
            .await
            .unwrap();
        let encoded = server
            .join()
            .unwrap()
            .expect("pull sends X-Registry-Auth header");
        let decoded = base64::Engine::decode(&base64::prelude::BASE64_STANDARD, &encoded)
            .or_else(|_| base64::Engine::decode(&base64::prelude::BASE64_URL_SAFE, &encoded))
            .unwrap();
        let text = String::from_utf8(decoded).unwrap();
        assert!(text.contains("\"registrytoken\":\"configured\""), "{text}");
    }

    fn mock_pull(
        socket: &std::path::Path,
        reply: &'static str,
    ) -> std::thread::JoinHandle<Option<String>> {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let path = first
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let mut auth = None;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("x-registry-auth")
                    {
                        auth = Some(value.trim().to_owned());
                    }
                }
                let body = if path.contains("/images/create?") {
                    reply
                } else {
                    "{}"
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                if path.contains("/images/create?") {
                    return auth;
                }
            }
            None
        })
    }

    fn run_broken_login(test: &str) -> bool {
        if std::env::var_os("UWE_TEST_BROKEN_LOGIN").is_some() {
            return true;
        }
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("config.json"), "{broken").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--test-threads=1"])
            .env("UWE_TEST_BROKEN_LOGIN", "1")
            .env("DOCKER_CONFIG", folder.path())
            .env("HOME", folder.path())
            .env_remove("XDG_RUNTIME_DIR")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        assert!(
            stdout.contains("1 passed"),
            "the child ran no test: {stdout}"
        );
        false
    }

    #[tokio::test]
    async fn ignores_broken_login() {
        if !run_broken_login("image::tests::ignores_broken_login") {
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let socket = folder.path().join("engine.sock");
        let server = mock_pull(&socket, "{\"status\":\"pulled\"}\n");
        let engine = ContainerEngine::connect(socket.to_str().unwrap())
            .await
            .unwrap();
        pull(&engine, "debian:12", None)
            .await
            .expect("pulls public image despite broken login file");
        assert_eq!(server.join().unwrap(), None);
    }

    #[tokio::test]
    async fn reports_broken_login() {
        if !run_broken_login("image::tests::reports_broken_login") {
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let socket = folder.path().join("engine.sock");
        let reply = "{\"errorDetail\":{\"message\":\"pull access denied for private.example.org/team/tool:1\"}}\n";
        let server = mock_pull(&socket, reply);
        let engine = ContainerEngine::connect(socket.to_str().unwrap())
            .await
            .unwrap();
        let error = pull(&engine, "private.example.org/team/tool:1", None)
            .await
            .expect_err("registry refuses");
        assert!(
            matches!(error, ExecutorError::MissingImage { .. }),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("pull access denied"), "{message}");
        assert!(
            message.contains("invalid registry credential file"),
            "{message}"
        );
        assert_eq!(server.join().unwrap(), None);
    }
}
